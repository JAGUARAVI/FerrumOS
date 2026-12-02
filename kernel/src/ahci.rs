//! Native AHCI/SATA driver for real x86_64 hardware: PCI class 0x010601,
//! ABAR in BAR5, polled command issue through the port command list, a
//! register H2D FIS and a one-entry PRDT.
//!
//! Scope is deliberately small and robust: IDENTIFY DEVICE, 48-bit LBA
//! `READ DMA EXT` / `WRITE DMA EXT`, and one command slot per port at a time.
//! There are no interrupts, no MSI, no port multiplier support and no hotplug
//! handling.  Ports are only programmed when `PxSSTS.DET` reports a device, so
//! a machine without AHCI disks boots exactly as before.

use crate::pci::{self, PciDevice};
use crate::pmm;
use crate::sync::{IrqSpinLock, SpinLock};
use crate::vmm;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{fence, AtomicPtr, AtomicU32, AtomicU8, AtomicU64, Ordering};

/// Allocate a zeroed DMA page usable by this controller.  A CAP.S64=0 HBA
/// cannot address physical memory above 4 GiB; refuse rather than program a
/// truncated address that would DMA into the wrong page.
fn dma_page(s64: bool) -> Result<u64, AhciError> {
    let pa = pmm::alloc_zeroed_page().ok_or(AhciError::OutOfMemory)?;
    if !s64 && pa >= 0x1_0000_0000 {
        pmm::free_page(pa);
        return Err(AhciError::OutOfMemory);
    }
    Ok(pa)
}

/// Kernel device window used when the ABAR sits above the identity map.
pub const DEVICE_WINDOW: u64 = 0xFFFF_C300_0000_0000;

const MAX_PORTS: usize = 32;
const PORT_STRIDE: u32 = 0x80;
const PORT_BASE: u32 = 0x100;
const SECTOR_SIZE: usize = 512;
const SIGNATURE: &[u8] = b"AHCI-DISK-OK";

// HBA registers.
const CAP: u32 = 0x00;
const GHC: u32 = 0x04;
const IS: u32 = 0x08;
const PI: u32 = 0x0C;
const VS: u32 = 0x10;

const GHC_AE: u32 = 1 << 31;
const GHC_HR: u32 = 1 << 0;
const GHC_IE: u32 = 1 << 1;

// Port registers.
const PX_CLB: u32 = 0x00;
const PX_CLBU: u32 = 0x04;
const PX_FB: u32 = 0x08;
const PX_FBU: u32 = 0x0C;
const PX_IS: u32 = 0x10;
const PX_IE: u32 = 0x14;
const PX_CMD: u32 = 0x18;
const PX_TFD: u32 = 0x20;
const PX_SIG: u32 = 0x24;
const PX_SSTS: u32 = 0x28;
const PX_SERR: u32 = 0x30;
const PX_CI: u32 = 0x38;

const PXCMD_ST: u32 = 1 << 0;
const PXCMD_SUD: u32 = 1 << 1;
const PXCMD_FRE: u32 = 1 << 4;
const PXCMD_FR: u32 = 1 << 14;
const PXCMD_CR: u32 = 1 << 15;

const TFD_ERR: u32 = 1 << 0;
const TFD_DRQ: u32 = 1 << 3;
const TFD_DF: u32 = 1 << 5;
const TFD_BSY: u32 = 1 << 7;

const PXIS_TFES: u32 = 1 << 30;

const SIG_ATA: u32 = 0x0000_0101;
const SIG_ATAPI: u32 = 0xEB14_0101;
const SIG_PMP: u32 = 0x9669_0101;

// ATA commands.
const ATA_IDENTIFY: u8 = 0xEC;
const ATA_READ_DMA: u8 = 0x20;
const ATA_WRITE_DMA: u8 = 0x30;
const ATA_READ_DMA_EXT: u8 = 0x25;
const ATA_WRITE_DMA_EXT: u8 = 0x35;
const ATA_FLUSH_CACHE: u8 = 0xE7;
const ATA_FLUSH_CACHE_EXT: u8 = 0xEA;

/// Largest single AHCI transfer the driver issues.  One PRDT entry can
/// describe 4 MiB; 256 KiB keeps one command's completion bounded on real
/// hardware while amortising the command setup over 512 sectors.  A shorter
/// bound made a polled 4 KiB command cost one PIT tick under QEMU TCG (about
/// 0.5 MiB/s); 256 KiB restores a usable batch without unbounded latency.
const AHCI_MAX_TRANSFER: usize = 256 * 1024;

/// Per-port DMA bounce window.  Every transfer is copied through this buffer:
/// a caller's buffer is a *virtual* address, and per-task kernel stacks live in
/// the high half, so a stack `Block` temporary is not a physical address even
/// though the kernel heap is identity-mapped.  virtio-blk has always bounced
/// for the same reason; AHCI/NVMe used a 4 KiB bounce page before the
/// multi-sector work.
const BOUNCE_BYTES: usize = 256 * 1024;

/// Shared DMA bounce window.  Every AHCI command is serialised by
/// `AHCI_IO_LOCK`, so one buffer serves every port.  It lives in the kernel
/// image (< 64 MiB), so it is identity-mapped, physically contiguous and below
/// the 32-bit HBA limit even on an S64=0 controller; unlike an
/// `alloc_contig(16)` attempt at probe time, it cannot fail and silently fall
/// back to a single 4 KiB page.
#[repr(C, align(4096))]
struct Bounce([u8; BOUNCE_BYTES]);
static mut AHCI_BOUNCE: Bounce = Bounce([0; BOUNCE_BYTES]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AhciError {
    NoController,
    NoPort,
    NoDisk,
    BadRequest,
    OutOfRange,
    Timeout,
    DeviceError,
    DeviceFault,
    OutOfMemory,
    MapFailed,
}

impl AhciError {
    pub fn text(self) -> &'static str {
        match self {
            AhciError::NoController => "no AHCI controller",
            AhciError::NoPort => "port not implemented",
            AhciError::NoDisk => "no disk on that port",
            AhciError::BadRequest => "bad request",
            AhciError::OutOfRange => "LBA outside the disk",
            AhciError::Timeout => "device timeout",
            AhciError::DeviceError => "device error (PxTFD.ERR)",
            AhciError::DeviceFault => "device fault (PxTFD.DF)",
            AhciError::OutOfMemory => "out of DMA memory",
            AhciError::MapFailed => "ABAR mapping failed",
        }
    }
}

/// Bounded polling helper.  The PIT wall clock is primary; the TSC fallback is
/// frequency-clamped so a bad TCG calibration cannot stretch a timeout into a
/// multi-minute hang.  A spin cap only matters if both clocks are frozen.
struct Waiter {
    deadline: crate::block::Deadline,
}

impl Waiter {
    fn new(limit_ms: u64) -> Self {
        Waiter {
            deadline: crate::block::Deadline::new(limit_ms),
        }
    }

    fn expired(&mut self) -> bool {
        self.deadline.expired()
    }
}

/// One lock serialises access to the one command slot, command table and DMA
/// bounce page.  Linux threads can issue concurrent reads through the VFS, and
/// without this lock two callers overwrite each other's PRDT/command header
/// while both wait on PxCI.  `SpinLock` (not IrqSpinLock) keeps the PIT and the
/// scheduler alive during a device timeout; no IRQ handler touches AHCI.
static AHCI_IO_LOCK: SpinLock = SpinLock::new();
static AHCI_CMDS: AtomicU64 = AtomicU64::new(0);
static AHCI_CMD_BYTES: AtomicU64 = AtomicU64::new(0);
static AHCI_LAST_BYTES: AtomicU64 = AtomicU64::new(0);
static AHCI_ERROR_LOGS: AtomicU32 = AtomicU32::new(0);
static AHCI_TIMEOUTS: AtomicU32 = AtomicU32::new(0);
static AHCI_RECOVERIES: AtomicU32 = AtomicU32::new(0);
static AHCI_LAST_IS: AtomicU32 = AtomicU32::new(0);
static AHCI_LAST_TFD: AtomicU32 = AtomicU32::new(0);
static AHCI_LAST_SERR: AtomicU32 = AtomicU32::new(0);
static AHCI_LAST_LBA: AtomicU64 = AtomicU64::new(0);
static AHCI_LAST_PORT: AtomicU8 = AtomicU8::new(0xFF);
const MAX_AHCI_ERROR_LOGS: u32 = 8;

/// One implemented SATA port with a disk.  All fields are immutable after
/// `probe`; commands reuse one command slot and one DMA bounce page.
#[derive(Clone, Copy)]
pub struct Port {
    pub index: u8,
    mmio: u64,
    clb_pa: u64,
    ct_pa: u64,
    dma_pa: u64,
    /// DMA-visible bounce window (`bounce_len` bytes, at least one page).
    bounce_pa: u64,
    bounce_len: usize,
    pub model: [u8; 41],
    pub serial: [u8; 21],
    pub sectors: u64,
    pub sector_size: u32,
    pub lba48: bool,
}

impl Port {
    #[inline(always)]
    fn rd(&self, off: u32) -> u32 {
        unsafe { read_volatile((self.mmio + off as u64) as *const u32) }
    }

    #[inline(always)]
    fn wr(&self, off: u32, value: u32) {
        unsafe { write_volatile((self.mmio + off as u64) as *mut u32, value) }
    }

    pub fn model_str(&self) -> &str {
        trim_ata_str(&self.model)
    }

    pub fn serial_str(&self) -> &str {
        trim_ata_str(&self.serial)
    }

    pub fn size_mib(&self) -> u64 {
        self.sectors
            .saturating_mul(self.sector_size as u64)
            / (1024 * 1024)
    }

    /// Build the command FIS/PRDT for one DMA transfer and wait for the port
    /// to clear PxCI.  Only command slot 0 is used, and callers hold
    /// `AHCI_IO_LOCK`, so the command table cannot be overwritten by a
    /// concurrent request.  `dma` is the physical address of the transfer
    /// buffer: the IDENTIFY/legacy helpers point at the internal bounce page,
    /// the block-layer extent path points straight at the caller's buffer
    /// (kernel memory is identity-mapped, so the virtual address is the
    /// physical address and the HBA can DMA into it directly).
    fn issue(
        &self,
        command: u8,
        lba: u64,
        count: u16,
        write: bool,
        dma: u64,
        bytes: usize,
    ) -> Result<(), AhciError> {
        if bytes > AHCI_MAX_TRANSFER || (bytes != 0 && dma == 0) {
            return Err(AhciError::BadRequest);
        }
        AHCI_CMDS.fetch_add(1, Ordering::Relaxed);
        AHCI_CMD_BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
        AHCI_LAST_BYTES.store(bytes as u64, Ordering::Relaxed);
        // A completion from a request that timed out just before the caller's
        // deadline may still clear PxCI.  Wait briefly and reuse that state
        // instead of immediately declaring the port broken.
        if self.rd(PX_CI) & 1 != 0 {
            let mut stale = Waiter::new(2_000);
            while self.rd(PX_CI) & 1 != 0 {
                if stale.expired() {
                    let is = self.rd(PX_IS);
                    let tfd = self.rd(PX_TFD);
                    let serr = self.rd(PX_SERR);
                    self.diag_error("busy", lba, is, tfd, serr);
                    self.recover();
                    return Err(AhciError::Timeout);
                }
                crate::block::poll_yield();
            }
            self.clear_errors();
        }

        // Command table: CFIS is 64 bytes, PRDT starts at 0x80.
        let prdtl = if bytes == 0 { 0u32 } else { 1 };
        unsafe {
            core::ptr::write_bytes(self.ct_pa as *mut u8, 0, 0x100);
            let ct = self.ct_pa as *mut u8;
            write_volatile(ct.add(0), 0x27); // H2D Register FIS
            write_volatile(ct.add(1), 0x80); // command, port multiplier 0
            write_volatile(ct.add(2), command);
            write_volatile(ct.add(3), 0); // features low
            write_volatile(ct.add(4), lba as u8);
            write_volatile(ct.add(5), (lba >> 8) as u8);
            write_volatile(ct.add(6), (lba >> 16) as u8);
            // IDENTIFY uses the device/head register value 0xA0 (drive 0);
            // LBA commands set bit 6 (LBA) and drive 0 => 0xE0.  LBA28
            // commands carry address bits 24..27 in the low nibble.
            let lba28 = command == ATA_READ_DMA || command == ATA_WRITE_DMA;
            let device = if command == ATA_IDENTIFY {
                0xA0
            } else if lba28 {
                0xE0 | ((lba >> 24) as u8 & 0x0F)
            } else {
                0xE0
            };
            write_volatile(ct.add(7), device);
            write_volatile(ct.add(8), if lba28 { 0 } else { (lba >> 24) as u8 });
            write_volatile(ct.add(9), if lba28 { 0 } else { (lba >> 32) as u8 });
            write_volatile(ct.add(10), if lba28 { 0 } else { (lba >> 40) as u8 });
            write_volatile(ct.add(11), 0); // features high
            write_volatile(ct.add(12), count as u8);
            write_volatile(ct.add(13), (count >> 8) as u8);
            write_volatile(ct.add(14), 0); // ICC
            write_volatile(ct.add(15), 0); // control

            if prdtl != 0 {
                // PRDT entry 0.  A zero-length command (FLUSH CACHE EXT) must
                // leave PRDTL=0 so the HBA never performs a stray DMA.
                let prdt = ct.add(0x80) as *mut u32;
                write_volatile(prdt.add(0), dma as u32);
                write_volatile(prdt.add(1), (dma >> 32) as u32);
                write_volatile(prdt.add(2), 0);
                write_volatile(
                    prdt.add(3),
                    ((bytes - 1) as u32 & 0x1F_FFFF) | (1 << 31),
                );
            }

            // Command header 0: CFL=5, W, PRDTL, CTBA.
            let clb = self.clb_pa as *mut u32;
            let cfl_w_prdt =
                5u32 | if write { 1 << 6 } else { 0 } | (prdtl << 16);
            write_volatile(clb.add(0), cfl_w_prdt);
            write_volatile(clb.add(1), 0);
            write_volatile(clb.add(2), self.ct_pa as u32);
            write_volatile(clb.add(3), (self.ct_pa >> 32) as u32);
        }

        self.wr(PX_IS, 0xFFFF_FFFF);
        self.wr(PX_SERR, 0xFFFF_FFFF);
        fence(Ordering::SeqCst);
        self.wr(PX_CI, 1);

        let mut wait = Waiter::new(10_000);
        loop {
            let ci = self.rd(PX_CI);
            let is = self.rd(PX_IS);
            if is & PXIS_TFES != 0 {
                let tfd = self.rd(PX_TFD);
                let serr = self.rd(PX_SERR);
                self.diag_error("task-file", lba, is, tfd, serr);
                self.clear_errors();
                self.recover();
                return Err(AhciError::DeviceError);
            }
            if ci & 1 == 0 {
                break;
            }
            if wait.expired() {
                let tfd = self.rd(PX_TFD);
                let serr = self.rd(PX_SERR);
                self.diag_error("timeout", lba, is, tfd, serr);
                self.clear_errors();
                self.recover();
                return Err(AhciError::Timeout);
            }
            crate::block::poll_yield();
        }

        let tfd = self.rd(PX_TFD);
        let is = self.rd(PX_IS);
        self.wr(PX_IS, 0xFFFF_FFFF);
        if tfd & TFD_ERR != 0 || is & PXIS_TFES != 0 {
            self.diag_error("complete-err", lba, is, tfd, self.rd(PX_SERR));
            self.recover();
            return Err(AhciError::DeviceError);
        }
        if tfd & TFD_DF != 0 {
            self.diag_error("fault", lba, is, tfd, self.rd(PX_SERR));
            self.recover();
            return Err(AhciError::DeviceFault);
        }
        Ok(())
    }

    /// Record the port state for a failed command and log it (bounded) so a
    /// recovered error is visible rather than silently retried.
    fn diag_error(&self, kind: &str, lba: u64, is: u32, tfd: u32, serr: u32) {
        AHCI_LAST_IS.store(is, Ordering::Relaxed);
        AHCI_LAST_TFD.store(tfd, Ordering::Relaxed);
        AHCI_LAST_SERR.store(serr, Ordering::Relaxed);
        AHCI_LAST_LBA.store(lba, Ordering::Relaxed);
        AHCI_LAST_PORT.store(self.index, Ordering::Relaxed);
        if kind == "timeout" || kind == "busy" {
            AHCI_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
        }
        AHCI_RECOVERIES.fetch_add(1, Ordering::Relaxed);
        let n = AHCI_ERROR_LOGS.fetch_add(1, Ordering::Relaxed);
        if n < MAX_AHCI_ERROR_LOGS {
            crate::kprintln!(
                "  ahci: port {} {} lba={} is={:#010x} tfd={:#06x} serr={:#010x} ci={:#x}{}",
                self.index,
                kind,
                lba,
                is,
                tfd,
                serr,
                self.rd(PX_CI),
                if n + 1 == MAX_AHCI_ERROR_LOGS {
                    " (further reports suppressed)"
                } else {
                    ""
                }
            );
        }
    }

    /// Public counters for diagnostics/tests:
    /// `(timeouts, recoveries, last_port, last_lba, last_is, last_tfd)`.
    pub fn error_stats() -> (u32, u32, u8, u64, u32, u32) {
        (
            AHCI_TIMEOUTS.load(Ordering::Relaxed),
            AHCI_RECOVERIES.load(Ordering::Relaxed),
            AHCI_LAST_PORT.load(Ordering::Relaxed),
            AHCI_LAST_LBA.load(Ordering::Relaxed),
            AHCI_LAST_IS.load(Ordering::Relaxed),
            AHCI_LAST_TFD.load(Ordering::Relaxed),
        )
    }

    fn clear_errors(&self) {
        self.wr(PX_IS, 0xFFFF_FFFF);
        self.wr(PX_SERR, 0xFFFF_FFFF);
    }

    /// Stop and restart the port after a timeout or task-file error.  This is
    /// the minimal recovery needed for a polled, single-command driver.
    fn recover(&self) {
        let cmd = self.rd(PX_CMD);
        self.wr(PX_CMD, cmd & !PXCMD_ST);
        let mut wait = Waiter::new(500);
        while self.rd(PX_CMD) & PXCMD_CR != 0 {
            if wait.expired() {
                break;
            }
            crate::block::poll_yield();
        }
        self.clear_errors();
        let cmd = self.rd(PX_CMD);
        self.wr(PX_CMD, cmd | PXCMD_FRE);
        wait = Waiter::new(500);
        while self.rd(PX_CMD) & PXCMD_FR == 0 {
            if wait.expired() {
                break;
            }
            crate::block::poll_yield();
        }
        self.wr(PX_CMD, self.rd(PX_CMD) | PXCMD_ST);
        wait = Waiter::new(500);
        while self.rd(PX_CMD) & PXCMD_CR == 0 {
            if wait.expired() {
                break;
            }
            crate::block::poll_yield();
        }
        self.wr(PX_IS, 0xFFFF_FFFF);
    }

    fn read_lba(&self, lba: u64) -> Result<(), AhciError> {
        if lba >= self.sectors {
            return Err(AhciError::OutOfRange);
        }
        let bytes = self.sector_size as usize;
        let (command, count) = if self.lba48 || lba >= 0x1000_0000 {
            (ATA_READ_DMA_EXT, 1)
        } else {
            (ATA_READ_DMA, 1)
        };
        let mut attempt = 0u32;
        loop {
            match self.issue(command, lba, count, false, self.dma_pa, bytes) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    // `issue` already recovered the port (stop/restart) on
                    // every error path; retry once more after that restart so
                    // a single lost completion does not surface as EIO.
                    if attempt >= 1 || !retryable(e) {
                        return Err(e);
                    }
                    attempt += 1;
                    self.recover();
                    let mut settle = Waiter::new(10);
                    while !settle.expired() {
                        crate::block::poll_yield();
                    }
                }
            }
        }
    }

    /// Read one sector into a caller buffer (block-layer adapter).
    pub fn read_sector_into(&self, lba: u64, out: &mut [u8]) -> Result<(), AhciError> {
        self.read_sectors_into(lba, 1, out)
    }

    /// Read a sector run into the caller's buffer.
    ///
    /// One AHCI command covers up to [`AHCI_MAX_TRANSFER`] bytes through the
    /// port's DMA bounce window (the caller's address is a virtual address:
    /// kernel stacks are mapped in the high half, so it must never be handed
    /// to the HBA).  Longer requests are split into windows, so an FFS2 4 KiB
    /// block, a FAT cluster or a page-cache readahead run costs one command
    /// per 64 KiB instead of one per sector.
    pub fn read_sectors_into(
        &self,
        lba: u64,
        count: usize,
        out: &mut [u8],
    ) -> Result<(), AhciError> {
        let ss = self.sector_size as usize;
        let bytes = ss * count;
        if count == 0 || out.len() < bytes {
            return Err(AhciError::BadRequest);
        }
        let end = lba.checked_add(count as u64).ok_or(AhciError::OutOfRange)?;
        if end > self.sectors {
            return Err(AhciError::OutOfRange);
        }
        let window = (AHCI_MAX_TRANSFER.min(self.bounce_len) / ss).max(1);
        let mut done = 0usize;
        while done < count {
            let n = (count - done).min(window);
            let cur = lba + done as u64;
            let chunk = n * ss;
            let command = if self.lba48 || cur >= 0x1000_0000 {
                ATA_READ_DMA_EXT
            } else {
                ATA_READ_DMA
            };
            let dma = self.bounce_pa;
            let mut attempt = 0u32;
            loop {
                match self.issue(command, cur, n as u16, false, dma, chunk) {
                    Ok(()) => break,
                    Err(e) => {
                        if attempt >= 1 || !retryable(e) {
                            return Err(e);
                        }
                        attempt += 1;
                        self.recover();
                        let mut settle = Waiter::new(10);
                        while !settle.expired() {
                            crate::block::poll_yield();
                        }
                    }
                }
            }
            unsafe {
                core::ptr::copy_nonoverlapping(
                    self.bounce_pa as *const u8,
                    out.as_mut_ptr().add(done * ss),
                    chunk,
                );
            }
            done += n;
        }
        Ok(())
    }

    /// Write one sector from a caller buffer (block-layer adapter).
    pub fn write_sector_from(
        &self,
        lba: u64,
        data: &[u8],
        protect_lba0: bool,
    ) -> Result<(), AhciError> {
        self.write_sectors_from(lba, 1, data, protect_lba0)
    }

    /// Write a sector run from the caller's buffer, one command per
    /// [`AHCI_MAX_TRANSFER`] window, staged through the port bounce window.
    /// There is no cache flush here: FFS2's commit protocol owns the
    /// data/metadata/superblock barriers and calls `flush_port` at each one.
    ///
    /// `protect_lba0` is the boot-disk policy from the block layer: LBA 0 of
    /// the disk the firmware booted from holds the MBR and stays read-only,
    /// while a whole-disk data volume (whose superblock is at LBA 0) is
    /// writable.
    pub fn write_sectors_from(
        &self,
        lba: u64,
        count: usize,
        data: &[u8],
        protect_lba0: bool,
    ) -> Result<(), AhciError> {
        if count == 0 || (lba == 0 && protect_lba0) {
            return Err(AhciError::OutOfRange);
        }
        let ss = self.sector_size as usize;
        let bytes = ss * count;
        if data.len() < bytes {
            return Err(AhciError::BadRequest);
        }
        let end = lba.checked_add(count as u64).ok_or(AhciError::OutOfRange)?;
        if end > self.sectors {
            return Err(AhciError::OutOfRange);
        }
        let window = (AHCI_MAX_TRANSFER.min(self.bounce_len) / ss).max(1);
        let mut done = 0usize;
        while done < count {
            let n = (count - done).min(window);
            let cur = lba + done as u64;
            let chunk = n * ss;
            let command = if self.lba48 || cur >= 0x1000_0000 {
                ATA_WRITE_DMA_EXT
            } else {
                ATA_WRITE_DMA
            };
            let dma = self.bounce_pa;
            unsafe {
                core::ptr::copy_nonoverlapping(
                    data.as_ptr().add(done * ss),
                    self.bounce_pa as *mut u8,
                    chunk,
                );
            }
            let mut attempt = 0u32;
            loop {
                match self.issue(command, cur, n as u16, true, dma, chunk) {
                    Ok(()) => break,
                    Err(e) => {
                        if attempt >= 1 || !retryable(e) {
                            return Err(e);
                        }
                        attempt += 1;
                        self.recover();
                        let mut settle = Waiter::new(10);
                        while !settle.expired() {
                            crate::block::poll_yield();
                        }
                    }
                }
            }
            done += n;
        }
        Ok(())
    }

    /// Flush the drive write cache (the FFS2 commit barrier).
    fn flush_cache(&self) -> Result<(), AhciError> {
        let command = if self.lba48 {
            ATA_FLUSH_CACHE_EXT
        } else {
            ATA_FLUSH_CACHE
        };
        let mut attempt = 0u32;
        loop {
            match self.issue(command, 0, 0, false, 0, 0) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    if attempt >= 1 || !retryable(e) {
                        return Err(e);
                    }
                    attempt += 1;
                    self.recover();
                    let mut settle = Waiter::new(10);
                    while !settle.expired() {
                        crate::block::poll_yield();
                    }
                }
            }
        }
    }

    #[allow(dead_code)]
    #[allow(dead_code)]
    fn write_lba(&self, lba: u64, data: &[u8]) -> Result<(), AhciError> {
        // LBA 0 is never written, even if a caller asks for it.
        if lba == 0 || lba >= self.sectors {
            return Err(AhciError::OutOfRange);
        }
        let bytes = self.sector_size as usize;
        if data.len() < bytes {
            return Err(AhciError::BadRequest);
        }
        let (command, count) = if self.lba48 || lba >= 0x1000_0000 {
            (ATA_WRITE_DMA_EXT, 1)
        } else {
            (ATA_WRITE_DMA, 1)
        };
        let mut attempt = 0u32;
        loop {
            unsafe {
                core::ptr::copy_nonoverlapping(data.as_ptr(), self.dma_pa as *mut u8, bytes);
            }
            match self.issue(command, lba, count, true, self.dma_pa, bytes) {
                Ok(()) => break,
                Err(e) => {
                    if attempt >= 1 || !retryable(e) {
                        return Err(e);
                    }
                    attempt += 1;
                    self.recover();
                    let mut settle = Waiter::new(10);
                    while !settle.expired() {
                        crate::block::poll_yield();
                    }
                }
            }
        }
        // No cache flush here: the caller's barrier (FFS2 commit phase) is
        // the durability point for a run of writes.
        Ok(())
    }

    fn identify(&mut self) -> Result<(), AhciError> {
        let mut attempt = 0;
        loop {
            unsafe {
                core::ptr::write_bytes(self.dma_pa as *mut u8, 0, SECTOR_SIZE);
            }
            match self.issue(ATA_IDENTIFY, 0, 0, false, self.dma_pa, SECTOR_SIZE) {
                Ok(()) => break,
                Err(e) if attempt < 2 => {
                    attempt += 1;
                    self.recover();
                    // A just-spun-up real drive can need a moment to answer.
                    let mut settle = Waiter::new(10);
                    while !settle.expired() {
                        crate::block::poll_yield();
                    }
                    if e == AhciError::DeviceFault {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }

        let id = unsafe { core::slice::from_raw_parts(self.dma_pa as *const u16, 256) };
        let lba_supported = id[49] & (1 << 9) != 0;
        if !lba_supported {
            return Err(AhciError::NoDisk);
        }
        let lba48 = (id[83] & (1 << 10) != 0) && (id[86] & (1 << 10) != 0);
        let sectors48 = (id[100] as u64)
            | ((id[101] as u64) << 16)
            | ((id[102] as u64) << 32)
            | ((id[103] as u64) << 48);
        let sectors28 = (id[60] as u64) | ((id[61] as u64) << 16);
        let sectors = if lba48 && sectors48 != 0 {
            sectors48
        } else {
            sectors28
        };
        if sectors == 0 {
            return Err(AhciError::NoDisk);
        }

        let mut sector_size = SECTOR_SIZE as u32;
        // ATA8-ACS word 106 bits 15:14:12 == 0b101 means words 117-118 are
        // valid and hold the logical sector size in 16-bit words.
        if (id[106] & 0xD000) == 0x5000 {
            let words = (id[117] as u32) | ((id[118] as u32) << 16);
            let bytes = words.saturating_mul(2);
            // The block/filesystem layer implements exactly 512- and
            // 4096-byte logical sectors.  Refuse other reported geometries
            // instead of silently treating them as 512-byte media.
            if bytes != 512 && bytes != 4096 {
                return Err(AhciError::BadRequest);
            }
            sector_size = bytes;
        }

        let mut model = [0u8; 41];
        ata_word_string(id, 27, 20, &mut model);
        let mut serial = [0u8; 21];
        ata_word_string(id, 10, 10, &mut serial);
        self.model = model;
        self.serial = serial;
        self.sectors = sectors;
        self.sector_size = sector_size;
        self.lba48 = lba48;
        Ok(())
    }
}

/// IDENTIFY strings are stored as big-endian 16-bit words, with trailing
/// spaces.  `out` is NUL-terminated by the zeroed backing array.
fn ata_word_string(id: &[u16], offset: usize, words: usize, out: &mut [u8]) {
    let mut n = 0usize;
    for i in 0..words {
        let w = id[offset + i];
        if n + 1 < out.len() {
            out[n] = (w >> 8) as u8;
            out[n + 1] = (w & 0xFF) as u8;
            n += 2;
        }
    }
    while n > 0 && (out[n - 1] == b' ' || out[n - 1] == 0) {
        n -= 1;
    }
}

fn trim_ata_str(buf: &[u8]) -> &str {
    let mut len = buf.len();
    while len > 0 && (buf[len - 1] == 0 || buf[len - 1] == b' ') {
        len -= 1;
    }
    core::str::from_utf8(&buf[..len]).unwrap_or("?").trim()
}

#[derive(Clone, Copy)]
pub struct Controller {
    pub vendor: u16,
    pub device: u16,
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
    pub bar: u64,
    pub mapped: bool,
    pub bar_size: u64,
    pub version: u32,
    pub cap: u32,
    pub pi: u32,
    pub slots: u8,
    pub s64: bool,
    mmio: u64,
    ports: [Option<Port>; MAX_PORTS],
}

impl Controller {
    fn new(dev: &PciDevice, mmio: u64, bar: u64, mapped: bool) -> Self {
        Controller {
            vendor: dev.vendor,
            device: dev.device,
            bus: dev.bus,
            dev: dev.dev,
            func: dev.func,
            bar,
            mapped,
            bar_size: 0,
            version: 0,
            cap: 0,
            pi: 0,
            slots: 1,
            s64: false,
            mmio,
            ports: [None; MAX_PORTS],
        }
    }

    #[inline(always)]
    fn rd(&self, off: u32) -> u32 {
        unsafe { read_volatile((self.mmio + off as u64) as *const u32) }
    }

    #[inline(always)]
    fn wr(&self, off: u32, value: u32) {
        unsafe { write_volatile((self.mmio + off as u64) as *mut u32, value) }
    }

    fn reset(&mut self) -> Result<(), AhciError> {
        // AE must be set before the register set is usable.
        self.wr(GHC, self.rd(GHC) | GHC_AE);
        let mut wait = Waiter::new(1000);
        while self.rd(GHC) & GHC_AE == 0 {
            if wait.expired() {
                return Err(AhciError::Timeout);
            }
            crate::block::poll_yield();
        }
        self.wr(GHC, GHC_AE | GHC_HR);
        wait = Waiter::new(2000);
        while self.rd(GHC) & GHC_HR != 0 {
            if wait.expired() {
                return Err(AhciError::Timeout);
            }
            crate::block::poll_yield();
        }
        // HR clears AE on many implementations; restore it before touching
        // any port register.
        self.wr(GHC, self.rd(GHC) | GHC_AE);
        wait = Waiter::new(1000);
        while self.rd(GHC) & GHC_AE == 0 {
            if wait.expired() {
                return Err(AhciError::Timeout);
            }
            crate::block::poll_yield();
        }
        self.wr(GHC, self.rd(GHC) & !GHC_IE); // polled driver
        self.wr(IS, 0xFFFF_FFFF);
        Ok(())
    }

    fn probe_ports(&mut self) {
        let np = ((self.cap & 0x1F) + 1) as usize;
        let count = np.min(MAX_PORTS);
        for index in 0..count {
            if self.pi & (1 << index) == 0 {
                continue;
            }
            // Px registers run 0x80 bytes from PORT_BASE.  A controller can
            // advertise many ports in a BAR too small to contain them; do not
            // dereference past the mapped window.
            let port_off = PORT_BASE as u64 + index as u64 * PORT_STRIDE as u64;
            if port_off + 0x80 > self.bar_size {
                continue;
            }
            let mmio = self.mmio + port_off;
            match Port::setup(mmio, index, self.s64) {
                Ok(Some(p)) => self.ports[index] = Some(p),
                Ok(None) | Err(_) => {}
            }
        }
    }

    fn port(&self, index: usize) -> Option<Port> {
        if index >= MAX_PORTS {
            return None;
        }
        self.ports[index]
    }
}

impl Port {
    /// Configure one port: spin up, wait for BSY/DRQ, allocate CLB/FIS/CT/DMA
    /// pages and start the port.  Returns `Ok(None)` for an empty or
    /// non-ATA port, which is normal on real controllers.
    fn setup(mmio: u64, index: usize, s64: bool) -> Result<Option<Port>, AhciError> {
        let mut p = Port {
            index: index as u8,
            mmio,
            clb_pa: 0,
            ct_pa: 0,
            dma_pa: 0,
            bounce_pa: 0,
            bounce_len: 0,
            model: [0; 41],
            serial: [0; 21],
            sectors: 0,
            sector_size: SECTOR_SIZE as u32,
            lba48: false,
        };

        // Give link training a bounded amount of time after HBA reset.  An
        // empty port usually stays at DET=0; a populated one moves through
        // DET=1 to DET=3 quickly.
        let mut ssts = p.rd(PX_SSTS);
        if ssts & 0x0F != 3 {
            let mut wait = Waiter::new(2000);
            let mut empty_wait = Waiter::new(150);
            loop {
                let det = ssts & 0x0F;
                if det == 3 {
                    break;
                }
                if wait.expired() || (det == 0 && empty_wait.expired()) {
                    return Ok(None);
                }
                crate::block::poll_yield();
                ssts = p.rd(PX_SSTS);
            }
        }
        // Spin up (SUD) and wait for BSY/DRQ to clear.  QEMU's ich9-ahci
        // preserves its reset DRQ bit until the FIS engine starts and a real
        // device cannot clear a stale DRQ before receiving a command, so a
        // DRQ that outlives BSY for 100 ms is treated as a reset quirk.
        let cmd = p.rd(PX_CMD);
        if cmd & PXCMD_SUD == 0 {
            p.wr(PX_CMD, cmd | PXCMD_SUD);
        }
        let mut stale_drq = Waiter::new(100);
        let mut wait = Waiter::new(15_000);
        loop {
            let tfd = p.rd(PX_TFD);
            if tfd & (TFD_BSY | TFD_DRQ) == 0 {
                break;
            }
            if tfd & TFD_BSY == 0 && stale_drq.expired() {
                break;
            }
            if wait.expired() {
                return Ok(None);
            }
            crate::block::poll_yield();
        }

        // Stop the port and its FIS engine before reprogramming addresses.
        let cmd = p.rd(PX_CMD);
        p.wr(PX_CMD, cmd & !PXCMD_ST);
        let mut wait = Waiter::new(500);
        while p.rd(PX_CMD) & PXCMD_CR != 0 {
            if wait.expired() {
                return Err(AhciError::Timeout);
            }
            crate::block::poll_yield();
        }
        let cmd = p.rd(PX_CMD);
        p.wr(PX_CMD, cmd & !PXCMD_FRE);
        wait = Waiter::new(500);
        while p.rd(PX_CMD) & PXCMD_FR != 0 {
            if wait.expired() {
                return Err(AhciError::Timeout);
            }
            crate::block::poll_yield();
        }

        let clb_pa = dma_page(s64)?;
        let fb_pa = dma_page(s64)?;
        let ct_pa = dma_page(s64)?;
        let dma_pa = dma_page(s64)?;
        p.clb_pa = clb_pa;
        p.ct_pa = ct_pa;
        p.dma_pa = dma_pa;
        // The shared static bounce window is identity-mapped and physically
        // contiguous.  It is below 4 GiB (the kernel image is at 16 MiB), so
        // it is valid for both S64=1 and S64=0 controllers.
        let _ = s64;
        p.bounce_pa = core::ptr::addr_of!(AHCI_BOUNCE) as u64;
        p.bounce_len = BOUNCE_BYTES;

        p.wr(PX_CLB, clb_pa as u32);
        p.wr(PX_CLBU, if s64 { (clb_pa >> 32) as u32 } else { 0 });
        p.wr(PX_FB, fb_pa as u32);
        p.wr(PX_FBU, if s64 { (fb_pa >> 32) as u32 } else { 0 });
        p.wr(PX_IE, 0);
        p.wr(PX_SERR, 0xFFFF_FFFF);
        p.wr(PX_IS, 0xFFFF_FFFF);
        // PxSCTL.DET = 0 (no device reset) is the reset default; leave it.

        p.wr(PX_CMD, p.rd(PX_CMD) | PXCMD_FRE);
        let mut wait = Waiter::new(500);
        while p.rd(PX_CMD) & PXCMD_FR == 0 {
            if wait.expired() {
                return Err(AhciError::Timeout);
            }
            crate::block::poll_yield();
        }
        p.wr(PX_CMD, p.rd(PX_CMD) | PXCMD_ST);
        wait = Waiter::new(500);
        while p.rd(PX_CMD) & PXCMD_CR == 0 {
            if wait.expired() {
                return Err(AhciError::Timeout);
            }
            crate::block::poll_yield();
        }

        // PxSIG is only valid once the FIS receive engine is running; the
        // reset value is 0xFFFFFFFF on QEMU and on real controllers.
        let sig = p.rd(PX_SIG);
        if sig == SIG_ATAPI || sig == SIG_PMP || sig != SIG_ATA {
            return Ok(None);
        }

        if p.identify().is_err() {
            crate::kprintln!("  ahci: port {} identify failed", index);
            // Leave the port running; another port may still have a usable
            // disk and the boot must continue.
            return Ok(None);
        }
        Ok(Some(p))
    }
}

/// Probe PCI for an AHCI controller and initialise its ports.  Never panics
/// and never waits indefinitely; a missing controller is a normal boot.
pub fn init() {
    let Some(dev) = find_controller() else {
        crate::kprintln!("  ahci: no AHCI/SATA controller, legacy block path unchanged");
        return;
    };
    let mut ctrl = match Controller::probe(&dev) {
        Ok(c) => c,
        Err(e) => {
            crate::kprintln!(
                "  ahci: controller {:04x}:{:04x} unusable: {}",
                dev.vendor,
                dev.device,
                e.text()
            );
            return;
        }
    };

    let major = (ctrl.version >> 16) & 0xFFFF;
    let minor = ctrl.version & 0xFFFF;
    crate::kprintln!(
        "  ahci: {:04x}:{:04x} at PCI {:02x}:{:02x}.{} ABAR={:#x}{} version {}.{} ports={} PI={:#x} slots={} {}",
        ctrl.vendor,
        ctrl.device,
        ctrl.bus,
        ctrl.dev,
        ctrl.func,
        ctrl.bar,
        if ctrl.mapped { " (mapped)" } else { "" },
        major,
        minor,
        (ctrl.cap & 0x1F) + 1,
        ctrl.pi,
        ctrl.slots,
        if ctrl.s64 { "64-bit DMA" } else { "32-bit DMA" }
    );

    let mut disks = 0usize;
    for i in 0..MAX_PORTS {
        if let Some(p) = ctrl.ports[i] {
            disks += 1;
            crate::kprintln!(
                "  ahci: port {}: {} serial={} {} sectors x {} B ({} MiB){}",
                p.index,
                p.model_str(),
                if p.serial_str().is_empty() {
                    "?"
                } else {
                    p.serial_str()
                },
                p.sectors,
                p.sector_size,
                p.size_mib(),
                if p.lba48 { ", LBA48" } else { "" }
            );
        }
    }
    if disks == 0 {
        crate::kprintln!("  ahci: controller ready, no ATA disk on implemented ports");
    }

    let _g = AHCI_LOCK.lock();
    unsafe {
        let slot = &mut *core::ptr::addr_of_mut!(AHCI);
        *slot = Some(ctrl);
        if let Some(c) = slot.as_ref() {
            AHCI_PTR.store(c as *const Controller as *mut Controller, Ordering::Release);
        }
    }
}

impl Controller {
    fn probe(dev: &PciDevice) -> Result<Self, AhciError> {
        pci::enable_device(dev); // memory decode + bus mastering
        let bar = dev.bar[5];
        if bar == 0 {
            return Err(AhciError::NoController);
        }
        let bar_size = if dev.bar_size[5] != 0 {
            (dev.bar_size[5] as u64).clamp(0x1000, 0x1_0000)
        } else {
            0x2000
        };
        let offset = bar & 0xFFF;
        let pages = ((offset + bar_size + 4095) / 4096).max(1);
        let Some(bar_end) = bar.checked_add(bar_size) else {
            return Err(AhciError::NoController);
        };
        if bar_end > (1u64 << 52) || offset + bar_size > (1u64 << 52) {
            return Err(AhciError::NoController);
        }
        let (mmio, mapped) = if bar_end <= vmm::PHYS_MAX {
            (bar, false)
        } else {
            let mut p = 0u64;
            while p < pages {
                let Some(pa) = (bar & !0xFFF).checked_add(p * 4096) else {
                    return Err(AhciError::MapFailed);
                };
                if pa >= (1u64 << 52) {
                    return Err(AhciError::MapFailed);
                }
                if !unsafe {
                    vmm::map_page(
                        vmm::kernel_pml4_phys(),
                        DEVICE_WINDOW + p * 4096,
                        pa,
                        vmm::PRESENT | vmm::WRITE | vmm::PCD | vmm::NX,
                        || pmm::alloc_zeroed_page(),
                    )
                } {
                    return Err(AhciError::MapFailed);
                }
                p += 1;
            }
            unsafe { vmm::flush_tlb() };
            (DEVICE_WINDOW + offset, true)
        };

        let mut ctrl = Controller::new(dev, mmio, bar, mapped);
        ctrl.bar_size = offset + bar_size;
        ctrl.reset()?;
        ctrl.cap = ctrl.rd(CAP);
        ctrl.version = ctrl.rd(VS);
        ctrl.pi = ctrl.rd(PI);
        ctrl.slots = (((ctrl.cap >> 8) & 0x1F) + 1) as u8;
        ctrl.s64 = ctrl.cap & (1 << 31) != 0;
        ctrl.probe_ports();
        Ok(ctrl)
    }
}

// ---------------------------------------------------------------------------
// PCI discovery
// ---------------------------------------------------------------------------

fn is_ahci(d: &PciDevice) -> bool {
    (d.class == 0x01 && d.subclass == 0x06 && d.prog_if == 0x01)
        || (d.vendor == 0x8086 && d.device == 0x2922)
}

/// Build a `PciDevice` for one BDF with just the fields AHCI needs.  BARs are
/// left alone until the class matches, so probing never touches unrelated
/// devices on real hardware.
fn device_at(bus: u8, dev: u8, func: u8) -> Option<PciDevice> {
    let vendor = pci::read16(bus, dev, func, 0x00);
    if vendor == 0xFFFF {
        return None;
    }
    let mut d = PciDevice::empty();
    d.bus = bus;
    d.dev = dev;
    d.func = func;
    d.vendor = vendor;
    d.device = pci::read16(bus, dev, func, 0x02);
    d.class = pci::read8(bus, dev, func, 0x0B);
    d.subclass = pci::read8(bus, dev, func, 0x0A);
    d.prog_if = pci::read8(bus, dev, func, 0x09);
    d.header_type = pci::header_type(bus, dev, func);
    d.irq = pci::read8(bus, dev, func, 0x3C);
    if d.header_type & 0x7F != 0 {
        return None;
    }
    Some(d)
}

/// Read BAR5 (the ABAR).  A 64-bit BAR5 is read as a pair.
fn read_abar(d: &mut PciDevice) {
    let raw5 = pci::read32(d.bus, d.dev, d.func, 0x24);
    let kind = (raw5 >> 1) & 3;
    if raw5 & 1 == 0 && (kind == 0 || kind == 2) {
        d.bar[5] = (raw5 & 0xFFFF_FFF0) as u64;
        if kind == 2 {
            let upper = pci::read32(d.bus, d.dev, d.func, 0x28);
            d.bar[5] |= (upper as u64) << 32;
        }
        d.bar_size[5] = pci::bar_size(d.bus, d.dev, d.func, 5);
    }
}

fn scan_buses(lo: u8, hi: u8) -> Option<PciDevice> {
    for bus in lo..=hi {
        for dev in 0..32u8 {
            for func in 0..8u8 {
                let Some(mut d) = device_at(bus, dev, func) else {
                    continue;
                };
                if is_ahci(&d) {
                    read_abar(&mut d);
                    return Some(d);
                }
                if func == 0 && pci::header_type(bus, dev, func) & 0x80 == 0 {
                    break;
                }
            }
        }
    }
    None
}

fn find_controller() -> Option<PciDevice> {
    // The common case is function 0 on bus 0; only walk further when needed.
    scan_buses(0, 1).or_else(|| scan_buses(2, 255))
}

// ---------------------------------------------------------------------------
// Global controller and shell commands
// ---------------------------------------------------------------------------

static AHCI_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut AHCI: Option<Controller> = None;
/// Published once after `init`; `Controller` is immutable from then on and
/// lives in `.bss`, so callers can borrow it without copying 4,352 bytes
/// onto their stack (the old `snapshot() -> Option<Controller>` did that in
/// every block read, and two overlapping copies made
/// `read_port_sectors` an 8,392-byte frame).
static AHCI_PTR: AtomicPtr<Controller> = AtomicPtr::new(core::ptr::null_mut());

/// Borrow the controller.  The pointer is published with Release after the
/// one-time initialisation and never changes, so an Acquire load is enough.
fn snapshot() -> Option<&'static Controller> {
    let p = AHCI_PTR.load(Ordering::Acquire);
    if p.is_null() {
        None
    } else {
        Some(unsafe { &*p })
    }
}

pub fn present() -> bool {
    snapshot().is_some()
}

/// Enumerate the AHCI ports that have a usable ATA disk.  `index` is the
/// ordinal among disks, not the port number.  Returns
/// `(port, sector_count, sector_size)`.
pub fn disk_at(index: usize) -> Option<(u8, u64, u16)> {
    let c = snapshot()?;
    let mut n = 0usize;
    for i in 0..MAX_PORTS {
        if let Some(p) = c.ports[i] {
            if n == index {
                return Some((p.index, p.sectors, p.sector_size as u16));
            }
            n += 1;
        }
    }
    None
}

pub fn disk_count() -> usize {
    let Some(c) = snapshot() else { return 0 };
    let mut n = 0usize;
    for i in 0..MAX_PORTS {
        if c.ports[i].is_some() {
            n += 1;
        }
    }
    n
}

/// A single lost completion or task-file error is retryable after a port
/// restart; a reported device fault or a bad request is not.
fn retryable(e: AhciError) -> bool {
    matches!(e, AhciError::Timeout | AhciError::DeviceError)
}

/// One sector through the AHCI DMA path.  `port` is the Px port number.
pub fn read_port_sector(port: usize, lba: u64, out: &mut [u8]) -> Result<(), AhciError> {
    read_port_sectors(port, lba, 1, out)
}

/// Read a sector run (one command per 64 KiB window) through the DMA path.
pub fn read_port_sectors(
    port: usize,
    lba: u64,
    count: usize,
    out: &mut [u8],
) -> Result<(), AhciError> {
    let _io = AHCI_IO_LOCK.lock();
    let c = snapshot().ok_or(AhciError::NoController)?;
    let p = c.port(port).ok_or(AhciError::NoDisk)?;
    p.read_sectors_into(lba, count, out)
}

pub fn write_port_sector(
    port: usize,
    lba: u64,
    data: &[u8],
    protect_lba0: bool,
) -> Result<(), AhciError> {
    write_port_sectors(port, lba, 1, data, protect_lba0)
}

pub fn write_port_sectors(
    port: usize,
    lba: u64,
    count: usize,
    data: &[u8],
    protect_lba0: bool,
) -> Result<(), AhciError> {
    let _io = AHCI_IO_LOCK.lock();
    let c = snapshot().ok_or(AhciError::NoController)?;
    let p = c.port(port).ok_or(AhciError::NoDisk)?;
    p.write_sectors_from(lba, count, data, protect_lba0)
}

/// Flush one port's drive write cache.  This is the block layer's `flush()`
/// primitive for AHCI and therefore the FFS2 commit barrier; before this
/// existed the block layer reported success without flushing anything.
pub fn flush_port(port: usize) -> Result<(), AhciError> {
    let _io = AHCI_IO_LOCK.lock();
    let c = snapshot().ok_or(AhciError::NoController)?;
    let p = c.port(port).ok_or(AhciError::NoDisk)?;
    p.flush_cache()
}

/// `ahci info`: controller and per-port disk identity.
pub fn info() {
    let Some(c) = snapshot() else {
        crate::kprintln!("ahci: no controller");
        return;
    };
    let major = (c.version >> 16) & 0xFFFF;
    let minor = c.version & 0xFFFF;
    crate::kprintln!(
        "ahci: {:04x}:{:04x} PCI {:02x}:{:02x}.{} ABAR={:#x}{} version {}.{} ports={} PI={:#x} slots={} {}",
        c.vendor,
        c.device,
        c.bus,
        c.dev,
        c.func,
        c.bar,
        if c.mapped { " (mapped uncached)" } else { " (identity)" },
        major,
        minor,
        (c.cap & 0x1F) + 1,
        c.pi,
        c.slots,
        if c.s64 { "S64=1" } else { "S64=0" }
    );
    let mut disks = 0usize;
    for i in 0..MAX_PORTS {
        if let Some(p) = c.ports[i] {
            disks += 1;
            crate::kprintln!(
                "  port {}: {} serial={} {} sectors x {} B ({} MiB){}",
                i,
                p.model_str(),
                if p.serial_str().is_empty() {
                    "?"
                } else {
                    p.serial_str()
                },
                p.sectors,
                p.sector_size,
                p.size_mib(),
                if p.lba48 { ", LBA48" } else { "" }
            );
        }
    }
    if disks == 0 {
        crate::kprintln!("ahci: no ATA disk attached");
    }
    crate::kprintln!(
        "ahci: commands={} bytes={} last_bytes={}",
        AHCI_CMDS.load(Ordering::Relaxed),
        AHCI_CMD_BYTES.load(Ordering::Relaxed),
        AHCI_LAST_BYTES.load(Ordering::Relaxed)
    );
}

/// `ahci selftest`: find the scratch disk by reading LBA 1 and looking for the
/// `AHCI-DISK-OK` marker.  Read-only.
pub fn selftest() {
    let mut found: Option<(usize, u64)> = None;
    if let Some(c) = snapshot() {
        for i in 0..MAX_PORTS {
            let Some(p) = c.ports[i] else { continue };
            if p.sectors < 2 {
                continue;
            }
            let size = p.sector_size as usize;
            let mut buf = alloc::vec![0u8; size];
            if p.read_lba(1).is_err() {
                continue;
            }
            unsafe {
                core::ptr::copy_nonoverlapping(
                    p.dma_pa as *const u8,
                    buf.as_mut_ptr(),
                    size.min(vmm::PAGE_SIZE as usize),
                );
            }
            if let Some(pos) = buf.windows(SIGNATURE.len()).position(|w| w == SIGNATURE) {
                found = Some((i, pos as u64));
                break;
            }
        }
    }
    match found {
        Some((port, off)) => {
            crate::kprintln!(
                "ahci selftest: signature AHCI-DISK-OK on port {} LBA 1 offset {:#x}",
                port,
                off
            );
            crate::kprintln!("AHCI SELFTEST OK");
        }
        None => {
            crate::kprintln!("ahci selftest: no disk has AHCI-DISK-OK at LBA 1");
            crate::kprintln!("AHCI SELFTEST FAILED");
        }
    }
}

/// `ahci read <port> <lba> [count]`: hex dump sectors.
pub fn read_dump(port: usize, lba: u64, count: usize) -> Result<(), AhciError> {
    if count == 0 || count > 64 {
        return Err(AhciError::BadRequest);
    }
    let c = snapshot().ok_or(AhciError::NoController)?;
    let p = c.port(port).ok_or(AhciError::NoDisk)?;
    let ss = p.sector_size as usize;
    let total = ss.checked_mul(count).ok_or(AhciError::BadRequest)?;
    let mut buf = alloc::vec![0u8; total];
    for n in 0..count {
        let at = lba.checked_add(n as u64).ok_or(AhciError::OutOfRange)?;
        p.read_lba(at)?;
        unsafe {
            core::ptr::copy_nonoverlapping(
                p.dma_pa as *const u8,
                buf.as_mut_ptr().add(n * ss),
                ss,
            );
        }
    }
    crate::kprintln!(
        "ahci: port {} LBA {} - {} ({} x {} B)",
        port,
        lba,
        lba.saturating_add(count as u64 - 1),
        count,
        ss
    );
    hexdump(lba, ss, &buf);
    Ok(())
}

/// `ahci write <port> <lba> <byte>`: write one sector with a repeated byte.
/// LBA 0 is always refused by the driver.
pub fn fill_sector(port: usize, lba: u64, byte: u8) -> Result<(), AhciError> {
    if lba == 0 {
        return Err(AhciError::OutOfRange);
    }
    let c = snapshot().ok_or(AhciError::NoController)?;
    let p = c.port(port).ok_or(AhciError::NoDisk)?;
    let ss = p.sector_size as usize;
    let buf = alloc::vec![byte; ss];
    p.write_lba(lba, &buf)?;
    crate::kprintln!(
        "ahci: wrote port {} LBA {} ({} bytes of {:#04x})",
        port,
        lba,
        ss,
        byte
    );
    Ok(())
}

fn hexdump(start_lba: u64, sector_size: usize, data: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for (row, chunk) in data.chunks(16).enumerate() {
        let addr = start_lba
            .saturating_mul(sector_size as u64)
            .saturating_add((row * 16) as u64);
        let mut line = [b' '; 96];
        let mut p = 0usize;
        for i in 0..16 {
            line[p] = HEX[((addr >> (60 - 4 * i)) & 0xF) as usize];
            p += 1;
        }
        line[p] = b' ';
        line[p + 1] = b':';
        p += 2;
        for &b in chunk {
            line[p] = b' ';
            line[p + 1] = HEX[(b >> 4) as usize];
            line[p + 2] = HEX[(b & 0xF) as usize];
            p += 3;
        }
        for _ in chunk.len()..16 {
            p += 3;
        }
        line[p] = b' ';
        line[p + 1] = b'|';
        p += 2;
        for &b in chunk {
            line[p] = if (0x20..=0x7E).contains(&b) { b } else { b'.' };
            p += 1;
        }
        for _ in chunk.len()..16 {
            line[p] = b' ';
            p += 1;
        }
        line[p] = b'|';
        p += 1;
        crate::kprintln!("{}", core::str::from_utf8(&line[..p]).unwrap_or("?"));
    }
}

/// Parse a decimal or `0x`-prefixed number.
fn parse_u64(s: &str) -> Option<u64> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        s.parse::<u64>().ok()
    }
}

/// Shell entry point for `ahci ...` (called from `kernel/src/shell.rs`).
pub fn shell(args: &[&str]) {
    if args.len() < 2 {
        usage();
        return;
    }
    match args[1] {
        "info" => info(),
        "selftest" => selftest(),
        "read" => {
            if args.len() < 4 {
                crate::kprintln!("usage: ahci read <port> <lba> [count]");
                return;
            }
            let (Some(port), Some(lba)) = (parse_u64(args[2]), parse_u64(args[3])) else {
                crate::kprintln!("ahci read: bad port or LBA");
                return;
            };
            let count = if args.len() > 4 {
                match parse_u64(args[4]) {
                    Some(n) => n as usize,
                    None => {
                        crate::kprintln!("ahci read: bad count");
                        return;
                    }
                }
            } else {
                1
            };
            if let Err(e) = read_dump(port as usize, lba, count) {
                crate::kprintln!("ahci read: {}", e.text());
            }
        }
        "write" => {
            if args.len() < 5 {
                crate::kprintln!("usage: ahci write <port> <lba> <byte>");
                return;
            }
            let (Some(port), Some(lba), Some(byte)) =
                (parse_u64(args[2]), parse_u64(args[3]), parse_u64(args[4]))
            else {
                crate::kprintln!("ahci write: bad port, LBA or byte");
                return;
            };
            if byte > 0xFF {
                crate::kprintln!("ahci write: byte must be 0..255");
                return;
            }
            if lba == 0 {
                crate::kprintln!("ahci write: refusing to write LBA 0");
                return;
            }
            if let Err(e) = fill_sector(port as usize, lba, byte as u8) {
                crate::kprintln!("ahci write: {}", e.text());
            }
        }
        _ => usage(),
    }
}

fn usage() {
    crate::kprintln!("usage: ahci info");
    crate::kprintln!("       ahci read <port> <lba> [count]");
    crate::kprintln!("       ahci selftest");
    crate::kprintln!("       ahci write <port> <lba> <byte>");
}
