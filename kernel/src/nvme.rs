//! NVMe controller driver: PCI discovery, controller reset, admin queues,
//! Identify, one polled I/O queue and 64-bit LBA read/write with PRP lists.
//!
//! The driver is deliberately small and synchronous: one admin and one I/O
//! queue pair, namespace 1 only.  When the function exposes MSI-X (or MSI) the
//! queue's completion vector is enabled and `submit` waits in `hlt` until the
//! handler runs; every wait still polls the CQ and remains bounded by
//! CAP.TO/fixed timeouts, and `nvme irq off` returns to pure polling.  A
//! missing controller is not fatal to boot.
//!
//! DMA memory comes from the physical memory manager and is addressed through
//! the kernel identity map. A BAR above the 8 GiB identity window is mapped
//! uncached into a private device window. On real hardware the identity-mapped
//! path relies on firmware MTRRs marking the BAR uncached; the mapped path
//! sets PCD explicitly.

use crate::msi::{self, Caps, MsixTable};
use crate::pci::{self, PciDevice};
use crate::pmm;
use crate::sync::SpinLock;
use crate::vmm;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};

/// Kernel virtual window used when BAR0 lies above the identity map. This is
/// a different PML4 slot from the e1000 window at 0xFFFF_C000_0000_0000.
const DEVICE_WINDOW: u64 = 0xFFFF_C200_0000_0000;

const PAGE: u64 = 4096;
const ADMIN_QID: u16 = 0;
const IO_QID: u16 = 1;
const DEFAULT_QUEUE_DEPTH: u16 = 16;
const MAX_IO_BYTES: usize = 1024 * 1024;
/// DMA bounce window for caller buffers.  Kernel stacks are mapped in the high
/// half, so a caller's virtual address is not always a physical address and
/// must never be handed to the controller as a PRP.
const BOUNCE_BYTES: usize = 64 * 1024;
const BOUNCE_PAGES: usize = BOUNCE_BYTES / 4096;
const IO_TIMEOUT_MS: u32 = 10_000;

// Controller registers (BAR0 offsets).
const REG_CAP: u32 = 0x0000;
const REG_VS: u32 = 0x0008;
const REG_INTMS: u32 = 0x000C;
const REG_CC: u32 = 0x0014;
const REG_CSTS: u32 = 0x001C;
const REG_AQA: u32 = 0x0024;
const REG_ASQ: u32 = 0x0028;
const REG_ACQ: u32 = 0x0030;
const DOORBELL_BASE: u32 = 0x1000;

const CC_EN: u32 = 1 << 0;
// CSS = 0 (NVM command set), MPS = 0 (4 KiB pages).
const CC_IOSQES_64: u32 = 6 << 16;
const CC_IOCQES_16: u32 = 4 << 20;

const CSTS_RDY: u32 = 1 << 0;
const CSTS_CFS: u32 = 1 << 1;

// Admin opcodes.
const ADMIN_CREATE_SQ: u8 = 0x01;
const ADMIN_CREATE_CQ: u8 = 0x05;
const ADMIN_IDENTIFY: u8 = 0x06;
const ADMIN_SET_FEATURES: u8 = 0x09;

// NVM I/O opcodes.
const NVM_FLUSH: u8 = 0x00;
const NVM_WRITE: u8 = 0x01;
const NVM_READ: u8 = 0x02;

const FEATURE_NUM_QUEUES: u32 = 0x07;
const CSS_NVM: u32 = 0;

/// Signature written at LBA 1 of the scratch disk by `tests/nvme/nvme_test.py`.
pub const SELFTEST_SIGNATURE: &[u8] = b"NVME-DISK-OK";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IrqMode {
    None,
    Msi,
    Msix,
}

impl IrqMode {
    fn as_str(self) -> &'static str {
        match self {
            IrqMode::None => "polled",
            IrqMode::Msi => "MSI",
            IrqMode::Msix => "MSI-X",
        }
    }

    fn code(self) -> u8 {
        match self {
            IrqMode::None => 0,
            IrqMode::Msi => 1,
            IrqMode::Msix => 2,
        }
    }
}

/// Hardware interrupts observed by the registered handler (interrupt context;
/// no locks are taken).
static NVME_HW_IRQ: AtomicU64 = AtomicU64::new(0);
/// Commands whose completion was consumed by the interrupt wait.
static NVME_IRQ_COMPLETIONS: AtomicU64 = AtomicU64::new(0);
/// Commands whose completion was consumed by polling while interrupts were
/// enabled (a lost/late MSI, or a no-IRQ configuration).
static NVME_POLLED_COMPLETIONS: AtomicU64 = AtomicU64::new(0);
/// Number of single-command waits that saw an implausible MSI count delta.
static NVME_IRQ_STORMS: AtomicU32 = AtomicU32::new(0);
static NVME_LAST_DELTA: AtomicU64 = AtomicU64::new(0);
/// Commands that waited with `hlt` (interrupts were enabled) versus bounded
/// polling (no live vector or IF=0 at entry).
static NVME_HLT_WAITS: AtomicU64 = AtomicU64::new(0);
static NVME_SPIN_WAITS: AtomicU64 = AtomicU64::new(0);

/// Interrupt handler: never touches the controller or the driver lock.  The
/// waiting `submit` observes the completion queue in memory.
fn nvme_irq() {
    NVME_HW_IRQ.fetch_add(1, Ordering::Relaxed);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NvmeError {
    NoDevice,
    NoBar,
    MapFailed,
    NoMemory,
    Unsupported,
    NoQueues,
    NotReady,
    NoNamespace,
    BadRequest,
    LbaOutOfRange,
    TooLarge,
    Timeout,
    ControllerFatal,
    Protocol,
    Command { sct: u8, sc: u16 },
}

impl NvmeError {
    pub fn as_str(self) -> &'static str {
        match self {
            NvmeError::NoDevice => "no NVMe controller",
            NvmeError::NoBar => "BAR0 missing or unusable",
            NvmeError::MapFailed => "cannot map BAR0",
            NvmeError::NoMemory => "out of DMA memory",
            NvmeError::Unsupported => "controller configuration unsupported",
            NvmeError::NoQueues => "cannot allocate an I/O queue",
            NvmeError::NotReady => "controller is not ready",
            NvmeError::NoNamespace => "namespace 1 is not usable",
            NvmeError::BadRequest => "bad request or buffer",
            NvmeError::LbaOutOfRange => "LBA out of range",
            NvmeError::TooLarge => "transfer too large",
            NvmeError::Timeout => "controller command timed out",
            NvmeError::ControllerFatal => "controller fatal status (CSTS.CFS)",
            NvmeError::Protocol => "completion did not match the command",
            NvmeError::Command { .. } => "controller rejected the command",
        }
    }
}

/// 64-byte submission queue entry.
#[repr(C)]
#[derive(Clone, Copy)]
struct Sqe {
    cdw0: u32,
    nsid: u32,
    cdw2: u32,
    cdw3: u32,
    mptr: u64,
    prp1: u64,
    prp2: u64,
    cdw10: u32,
    cdw11: u32,
    cdw12: u32,
    cdw13: u32,
    cdw14: u32,
    cdw15: u32,
}

const _: () = assert!(core::mem::size_of::<Sqe>() == 64);

impl Sqe {
    const fn empty() -> Self {
        Sqe {
            cdw0: 0,
            nsid: 0,
            cdw2: 0,
            cdw3: 0,
            mptr: 0,
            prp1: 0,
            prp2: 0,
            cdw10: 0,
            cdw11: 0,
            cdw12: 0,
            cdw13: 0,
            cdw14: 0,
            cdw15: 0,
        }
    }

    fn new(opcode: u8, nsid: u32) -> Self {
        let mut s = Sqe::empty();
        s.cdw0 = opcode as u32;
        s.nsid = nsid;
        s
    }

    fn cdw10(mut self, value: u32) -> Self {
        self.cdw10 = value;
        self
    }

    fn cdw11(mut self, value: u32) -> Self {
        self.cdw11 = value;
        self
    }

    fn prp1(mut self, value: u64) -> Self {
        self.prp1 = value;
        self
    }

    fn prp2(mut self, value: u64) -> Self {
        self.prp2 = value;
        self
    }
}

/// 16-byte completion queue entry.
#[repr(C)]
#[derive(Clone, Copy)]
struct Cqe {
    result: u32,
    rsvd: u32,
    sq_head: u16,
    sq_id: u16,
    cid: u16,
    status: u16,
}

const _: () = assert!(core::mem::size_of::<Cqe>() == 16);

#[derive(Clone, Copy)]
struct Queue {
    sq_phys: u64,
    cq_phys: u64,
    depth: u16,
    sq_tail: u16,
    cq_head: u16,
    phase: u16,
    cid: u16,
}

impl Queue {
    const fn empty() -> Self {
        Queue {
            sq_phys: 0,
            cq_phys: 0,
            depth: 0,
            sq_tail: 0,
            cq_head: 0,
            phase: 0,
            cid: 0,
        }
    }

    fn alloc(depth: u16) -> Result<Self, NvmeError> {
        if depth == 0 {
            return Err(NvmeError::BadRequest);
        }
        let sq = pmm::alloc_zeroed_page().ok_or(NvmeError::NoMemory)?;
        let cq = match pmm::alloc_zeroed_page() {
            Some(p) => p,
            None => {
                pmm::free_page(sq);
                return Err(NvmeError::NoMemory);
            }
        };
        // The first completion written by the controller has phase tag 1.
        Ok(Queue {
            sq_phys: sq,
            cq_phys: cq,
            depth,
            sq_tail: 0,
            cq_head: 0,
            phase: 1,
            cid: 0,
        })
    }
}

#[derive(Clone, Copy)]
pub struct NvmeInfo {
    pub model: [u8; 40],
    pub model_len: usize,
    pub serial: [u8; 20],
    pub serial_len: usize,
    pub firmware: [u8; 8],
    pub firmware_len: usize,
    pub ns_present: bool,
    pub nsze: u64,
    pub lba_size: u32,
    pub capacity_bytes: u64,
    pub lba_format: u8,
    pub lba_formats: u8,
    pub io_depth: u16,
    pub admin_depth: u16,
    pub bar: u64,
    pub mapped: bool,
    pub cfs: bool,
    pub version: u32,
    pub irq_kind: u8,
    pub irq_vector: u8,
    pub irq_completions: u64,
    pub polled_completions: u64,
    pub irq_storms: u32,
}

impl NvmeInfo {
    pub fn model_str(&self) -> &str {
        core::str::from_utf8(&self.model[..self.model_len]).unwrap_or("?")
    }

    pub fn serial_str(&self) -> &str {
        core::str::from_utf8(&self.serial[..self.serial_len]).unwrap_or("?")
    }

    pub fn firmware_str(&self) -> &str {
        core::str::from_utf8(&self.firmware[..self.firmware_len]).unwrap_or("?")
    }
}

struct Nvme {
    present: bool,
    dev: PciDevice,
    mmio: *mut u8,
    mapped: bool,
    bar: u64,
    bar_size: u64,
    dstrd: u32,
    timeout_ms: u32,
    cfs: bool,
    cap: u64,
    vs: u32,
    admin: Queue,
    admin_depth: u16,
    io: Queue,
    io_ready: bool,
    ns_present: bool,
    nsid: u32,
    nsze: u64,
    ncap: u64,
    lba_size: u32,
    lba_format: u8,
    lba_formats: u8,
    max_io_bytes: u32,
    identify_phys: u64,
    prp_list_phys: u64,
    /// DMA bounce window for caller buffers (see [`read_sectors`]).
    bounce_pa: u64,
    bounce_bytes: usize,
    model: [u8; 40],
    model_len: usize,
    serial: [u8; 20],
    serial_len: usize,
    firmware: [u8; 8],
    firmware_len: usize,
    caps: Caps,
    irq_mode: IrqMode,
    irq_vector: u8,
    msix: Option<MsixTable>,
}

impl Nvme {
    const fn empty() -> Self {
        Nvme {
            present: false,
            dev: PciDevice::empty(),
            mmio: core::ptr::null_mut(),
            mapped: false,
            bar: 0,
            bar_size: 0,
            dstrd: 0,
            timeout_ms: 5000,
            cfs: false,
            cap: 0,
            vs: 0,
            admin: Queue::empty(),
            admin_depth: 0,
            io: Queue::empty(),
            io_ready: false,
            ns_present: false,
            nsid: 1,
            nsze: 0,
            ncap: 0,
            lba_size: 0,
            lba_format: 0,
            lba_formats: 0,
            max_io_bytes: 0,
            identify_phys: 0,
            prp_list_phys: 0,
            bounce_pa: 0,
            bounce_bytes: 0,
            model: [0; 40],
            model_len: 0,
            serial: [0; 20],
            serial_len: 0,
            firmware: [0; 8],
            firmware_len: 0,
            caps: Caps::none(),
            irq_mode: IrqMode::None,
            irq_vector: 0,
            msix: None,
        }
    }

    #[inline]
    fn reg_read32(&self, offset: u32) -> u32 {
        unsafe { read_volatile(self.mmio.add(offset as usize) as *const u32) }
    }

    #[inline]
    fn reg_write32(&self, offset: u32, value: u32) {
        unsafe { write_volatile(self.mmio.add(offset as usize) as *mut u32, value) }
    }

    #[inline]
    fn reg_read64(&self, offset: u32) -> u64 {
        self.reg_read32(offset) as u64 | ((self.reg_read32(offset + 4) as u64) << 32)
    }

    #[inline]
    fn reg_write64(&self, offset: u32, value: u64) {
        self.reg_write32(offset, value as u32);
        self.reg_write32(offset + 4, (value >> 32) as u32);
    }

    fn info_local(&self) -> NvmeInfo {
        NvmeInfo {
            model: self.model,
            model_len: self.model_len,
            serial: self.serial,
            serial_len: self.serial_len,
            firmware: self.firmware,
            firmware_len: self.firmware_len,
            ns_present: self.ns_present,
            nsze: self.nsze,
            lba_size: self.lba_size,
            capacity_bytes: self.nsze.saturating_mul(self.lba_size as u64),
            lba_format: self.lba_format,
            lba_formats: self.lba_formats,
            io_depth: self.io.depth,
            admin_depth: self.admin_depth,
            bar: self.bar,
            mapped: self.mapped,
            cfs: self.cfs || (self.present && self.reg_read32(REG_CSTS) & CSTS_CFS != 0),
            version: self.vs,
            irq_kind: self.irq_mode.code(),
            irq_vector: self.irq_vector,
            irq_completions: NVME_IRQ_COMPLETIONS.load(Ordering::Relaxed),
            polled_completions: NVME_POLLED_COMPLETIONS.load(Ordering::Relaxed),
            irq_storms: NVME_IRQ_STORMS.load(Ordering::Relaxed),
        }
    }

    /// Reset the controller, set up the admin queue, enable MSI/MSI-X when the
    /// function offers it, Identify the controller and namespace 1, then create
    /// one I/O queue pair.
    unsafe fn init(&mut self) -> Result<(), NvmeError> {
        let Some(dev) = find_nvme() else {
            return Err(NvmeError::NoDevice);
        };
        self.dev = dev;
        pci::enable_device(&dev);
        self.caps = msi::probe(&dev);
        disable_pci_interrupts(&dev);

        let bar = dev.bar[0];
        if bar == 0 || (bar & 0xFFFF_FFFF_FFFF_F000) == 0xFFFF_FFFF_FFFF_F000 {
            return Err(NvmeError::NoBar);
        }
        let bar_size = if dev.bar_size[0] >= 0x1000 {
            dev.bar_size[0] as u64
        } else {
            0x4000
        };
        if bar_size > 16 * 1024 * 1024 {
            return Err(NvmeError::NoBar);
        }
        self.bar = bar;
        let Some(bar_end) = bar.checked_add(bar_size) else {
            return Err(NvmeError::NoBar);
        };
        if bar_end > (1u64 << 52) {
            return Err(NvmeError::NoBar);
        }
        self.bar_size = bar_size;
        if bar_end > vmm::PHYS_MAX {
            let pages = (bar_size + PAGE - 1) / PAGE;
            let mut page = 0;
            while page < pages {
                let Some(pa) = (bar & !0xFFF).checked_add(page * PAGE) else {
                    return Err(NvmeError::MapFailed);
                };
                if pa >= (1u64 << 52) {
                    return Err(NvmeError::MapFailed);
                }
                if !vmm::map_page(
                    vmm::kernel_pml4_phys(),
                    DEVICE_WINDOW + page * PAGE,
                    pa,
                    vmm::PRESENT | vmm::WRITE | vmm::PCD | vmm::NX,
                    || pmm::alloc_zeroed_page(),
                ) {
                    return Err(NvmeError::MapFailed);
                }
                page += 1;
            }
            vmm::flush_tlb();
            self.mapped = true;
            self.mmio = (DEVICE_WINDOW + (bar & 0xFFF)) as *mut u8;
        } else {
            self.mmio = bar as *mut u8;
        }

        let cap = self.reg_read64(REG_CAP);
        self.cap = cap;
        self.vs = self.reg_read32(REG_VS);
        let mqes = (cap & 0xFFFF) as u16;
        let cqr = (cap >> 16) & 0x1;
        let to = ((cap >> 24) & 0xFF) as u32;
        self.dstrd = ((cap >> 32) & 0xF) as u32;
        // The doorbell window is device-configured (CAP.DSTRD) and can be
        // larger than the mapped BAR.  Reject a configuration whose queue
        // doorbells would fall outside the mapping.
        let stride = 4u64 << self.dstrd;
        if self.dstrd > 4
            || (DOORBELL_BASE as u64)
                .checked_add(5 * stride + 4)
                .map_or(true, |end| end > bar_size)
        {
            return Err(NvmeError::NoBar);
        }
        // CAP.CQR only says whether the controller requires physically
        // contiguous queues; this driver always sets PC=1, so both values are
        // usable. Keep the bit decoded for diagnostics.
        let _contiguous_required = cqr != 0;
        self.timeout_ms = if to == 0 {
            5_000
        } else {
            (to * 500).clamp(5_000, 30_000)
        };
        let mpsmin = ((cap >> 48) & 0xF) as u32;
        let css = (cap >> 37) & 0xFF;
        if mpsmin != 0 || mqes == 0 || css & 0x1 == 0 {
            return Err(NvmeError::Unsupported);
        }

        // Interrupts are not used: mask them before the controller can DMA.
        self.reg_write32(REG_INTMS, 0xFFFF_FFFF);
        self.reg_write32(REG_CC, 0);
        self.wait_ready(false, self.timeout_ms)?;

        let depth = DEFAULT_QUEUE_DEPTH.min(mqes.saturating_add(1));
        self.admin = Queue::alloc(depth)?;
        self.admin_depth = depth;

        self.identify_phys = pmm::alloc_zeroed_page().ok_or(NvmeError::NoMemory)?;
        self.prp_list_phys = pmm::alloc_zeroed_page().ok_or(NvmeError::NoMemory)?;
        // Caller buffers are virtual addresses (kernel stacks are high-half
        // mapped), so every transfer is staged through this DMA window.  A
        // 64 KiB contiguous run keeps one command per 128 sectors; fall back
        // to one page when the PMM cannot provide it.
        let big = pmm::alloc_contig(BOUNCE_PAGES).unwrap_or(0);
        if big != 0 {
            self.bounce_pa = big;
            self.bounce_bytes = BOUNCE_BYTES;
        } else {
            self.bounce_pa = pmm::alloc_zeroed_page().ok_or(NvmeError::NoMemory)?;
            self.bounce_bytes = PAGE as usize;
        }

        self.reg_write32(
            REG_AQA,
            (depth as u32 - 1) | (((depth as u32) - 1) << 16),
        );
        self.reg_write64(REG_ASQ, self.admin.sq_phys);
        self.reg_write64(REG_ACQ, self.admin.cq_phys);
        // SHN = 0 (no shutdown notification), MPS = 0 (4 KiB pages),
        // IOSQES = 6 (64-byte SQE), IOCQES = 4 (16-byte CQE).
        self.reg_write32(REG_CC, CC_EN | CC_IOSQES_64 | CC_IOCQES_16 | (CSS_NVM << 4));
        self.wait_ready(true, self.timeout_ms)?;
        self.reg_write32(REG_INTMS, 0xFFFF_FFFF);

        // Enable the completion vector now so both admin and I/O commands use
        // it; if the capability/table validation fails, the controller stays
        // masked and every wait below falls back to polling.
        self.enable_irq();
        let result = self.init_after_irq(depth);
        if result.is_err() && self.irq_mode != IrqMode::None {
            self.disable_irq("controller init failed");
        }
        result?;

        self.present = true;
        Ok(())
    }

    unsafe fn init_after_irq(&mut self, depth: u16) -> Result<(), NvmeError> {
        self.identify_controller()?;
        self.set_num_queues()?;
        self.create_io_queues(depth)?;
        match self.identify_namespace(1) {
            Ok(()) => {}
            Err(e @ NvmeError::ControllerFatal) | Err(e @ NvmeError::Timeout) => {
                return Err(e);
            }
            Err(_) => {
                // A controller with no NSID 1 is still a working controller;
                // the shell reports the namespace as unavailable.
                self.ns_present = false;
            }
        }
        Ok(())
    }

    /// Virtual base of BAR0 (the mapped window when BAR0 is high, otherwise
    /// the identity address).
    fn bar_virt(&self) -> u64 {
        self.mmio as u64 - (self.bar & 0xFFF)
    }

    /// Program and enable MSI-X, else MSI, else stay polled.  Never fails the
    /// controller bring-up: a rejected table is a diagnostic and a fallback.
    unsafe fn enable_irq(&mut self) {
        if self.irq_mode != IrqMode::None {
            return;
        }
        if !self.caps.present() {
            crate::kprintln!(
                "  nvme: no MSI/MSI-X capability; completion polling stays active"
            );
            return;
        }
        let vector = if self.irq_vector != 0 {
            self.irq_vector
        } else {
            match crate::irq::alloc_vector("nvme") {
                Some(v) => {
                    self.irq_vector = v;
                    v
                }
                None => {
                    crate::kprintln!("  nvme: no free MSI vector; polling stays active");
                    return;
                }
            }
        };
        let dest = crate::apic::id();
        let mut err: Option<&'static str> = None;
        if let Some(_cap) = self.caps.msix {
            match msi::msix_table(&self.caps, 0, self.bar_virt(), self.bar_size) {
                Ok(table) => match msi::enable_msix(&self.dev, &self.caps, &table, vector, dest) {
                    Ok(()) => {
                        self.msix = Some(table);
                        self.irq_mode = IrqMode::Msix;
                    }
                    Err(e) => err = Some(e),
                },
                Err(e) => err = Some(e),
            }
        }
        if self.irq_mode == IrqMode::None && self.caps.msi.is_some() {
            match msi::enable_msi(&self.dev, &self.caps, vector, dest) {
                Ok(()) => self.irq_mode = IrqMode::Msi,
                Err(e) => err = Some(e),
            }
        }
        if self.irq_mode == IrqMode::None {
            crate::kprintln!(
                "  nvme: MSI/MSI-X setup failed ({}); completion polling stays active",
                err.unwrap_or("no usable capability")
            );
            // Do not leak a claimed MSI vector when no capability could be
            // programmed.  `nvme irq on` can allocate again later.
            if self.irq_vector != 0 {
                crate::irq::free_vector(self.irq_vector);
                self.irq_vector = 0;
            }
            return;
        }
        msi::register(vector, "nvme", nvme_irq);
        // Clear PCI Interrupt Disable (bit 10) so MSI/MSI-X can assert.
        let cur = self.dev.read32(0x04);
        self.dev
            .write32(0x04, (cur & 0xFFFF_0000) | ((cur as u16) & !(1 << 10)) as u32);
        // Unmask the controller's interrupt mask register.
        self.reg_write32(REG_INTMS, 0);
        crate::kprintln!(
            "  nvme: {} enabled on vector {:#04x} (dest LAPIC {})",
            self.irq_mode.as_str(),
            vector,
            dest
        );
    }

    /// Mask the function and the controller.  The vector/allocation and its
    /// counter are kept for diagnostics; `enable_irq` reprograms them.
    unsafe fn disable_irq(&mut self, reason: &str) {
        if self.irq_mode == IrqMode::None {
            return;
        }
        msi::disable(&self.dev, &self.caps);
        self.reg_write32(REG_INTMS, 0xFFFF_FFFF);
        self.irq_mode = IrqMode::None;
        self.msix = None;
        crate::kprintln!("  nvme: device interrupts masked ({})", reason);
    }

    fn irq_desc(&self) -> (u8, bool) {
        (self.irq_vector, self.irq_mode != IrqMode::None)
    }

    fn wait_ready(&mut self, want: bool, timeout_ms: u32) -> Result<(), NvmeError> {
        let start = crate::pit::tsc();
        loop {
            let csts = self.reg_read32(REG_CSTS);
            if csts & CSTS_CFS != 0 {
                self.cfs = true;
                return Err(NvmeError::ControllerFatal);
            }
            if (csts & CSTS_RDY != 0) == want {
                return Ok(());
            }
            if elapsed_ms(start) >= timeout_ms as u64 {
                self.cfs = csts & CSTS_CFS != 0;
                return Err(NvmeError::Timeout);
            }
            core::hint::spin_loop();
        }
    }

    unsafe fn admin_cmd(&mut self, sqe: Sqe, timeout_ms: u32) -> Result<Cqe, NvmeError> {
        let irq = if self.irq_mode != IrqMode::None {
            Some(self.irq_vector)
        } else {
            None
        };
        let result = submit(
            self.mmio,
            self.dstrd,
            ADMIN_QID,
            &mut self.admin,
            sqe,
            timeout_ms,
            irq,
        );
        self.check_irq_health(result.is_ok());
        result
    }

    unsafe fn io_cmd(&mut self, sqe: Sqe) -> Result<Cqe, NvmeError> {
        let irq = if self.irq_mode != IrqMode::None {
            Some(self.irq_vector)
        } else {
            None
        };
        let result = submit(
            self.mmio,
            self.dstrd,
            IO_QID,
            &mut self.io,
            sqe,
            IO_TIMEOUT_MS,
            irq,
        );
        if matches!(
            result,
            Err(NvmeError::Timeout)
                | Err(NvmeError::ControllerFatal)
                | Err(NvmeError::Protocol)
        ) {
            // The queue state is unknown after a lost completion. Do not issue
            // further commands until a future reset/recovery path exists.
            self.io_ready = false;
        }
        if matches!(result, Err(NvmeError::Timeout)) && self.irq_mode != IrqMode::None {
            self.disable_irq("I/O completion timeout");
        }
        self.check_irq_health(result.is_ok());
        result
    }

    /// A single command must not produce a burst of interrupts.  A delta
    /// above 8 is treated as a storm and the vector is masked; the command
    /// itself has still completed, and later waits poll.
    fn check_irq_health(&mut self, completed: bool) {
        if self.irq_mode == IrqMode::None || !completed {
            return;
        }
        if NVME_LAST_DELTA.load(Ordering::Relaxed) > 8 {
            NVME_IRQ_STORMS.fetch_add(1, Ordering::Relaxed);
            unsafe { self.disable_irq("interrupt storm guard") };
        }
    }

    unsafe fn identify_controller(&mut self) -> Result<(), NvmeError> {
        let sqe = Sqe::new(ADMIN_IDENTIFY, 0)
            .cdw10(1) // CNS = Identify Controller
            .prp1(self.identify_phys);
        self.admin_cmd(sqe, self.timeout_ms)?;
        let buf = core::slice::from_raw_parts(self.identify_phys as *const u8, 4096);
        self.serial_len = copy_ascii(&buf[0x04..0x18], &mut self.serial);
        self.model_len = copy_ascii(&buf[0x18..0x40], &mut self.model);
        self.firmware_len = copy_ascii(&buf[0x40..0x48], &mut self.firmware);

        // SQES/CQES: reject a controller that cannot do 64-byte SQE and
        // 16-byte CQE, which is the only format this driver supports.
        let sqes = buf[0x200];
        let cqes = buf[0x201];
        let sq_min = sqes & 0xF;
        let sq_max = (sqes >> 4) & 0xF;
        let cq_min = cqes & 0xF;
        let cq_max = (cqes >> 4) & 0xF;
        if !(sq_min <= 6 && 6 <= sq_max) || !(cq_min <= 4 && 4 <= cq_max) {
            return Err(NvmeError::Unsupported);
        }

        // MDTS limits a single transfer to 2^MDTS * 4 KiB (0 = no limit).
        let mdts = buf[0x4D] as u32;
        let by_mdts: u64 = if mdts == 0 {
            MAX_IO_BYTES as u64
        } else if mdts >= 8 {
            MAX_IO_BYTES as u64
        } else {
            PAGE << mdts
        };
        self.max_io_bytes = (by_mdts.min(MAX_IO_BYTES as u64) as u32).max(512);
        Ok(())
    }

    unsafe fn set_num_queues(&mut self) -> Result<(), NvmeError> {
        let sqe = Sqe::new(ADMIN_SET_FEATURES, 0)
            .cdw10(FEATURE_NUM_QUEUES)
            .cdw11(0); // request 1 submission and 1 completion queue
        let cqe = self.admin_cmd(sqe, self.timeout_ms)?;
        let nsqr = (cqe.result & 0xFFFF) as u32 + 1;
        let ncqr = (cqe.result >> 16) as u32 + 1;
        if nsqr < 1 || ncqr < 1 {
            return Err(NvmeError::NoQueues);
        }
        Ok(())
    }

    unsafe fn create_io_queues(&mut self, depth: u16) -> Result<(), NvmeError> {
        self.io = Queue::alloc(depth)?;
        let qsize = (depth as u32 - 1) << 16;

        // Completion queue: physically contiguous.  IEN follows the live
        // interrupt mode, so `nvme irq off` + a future queue rebuild cannot
        // accidentally leave the controller signalling an unmasked vector.
        let ien = if self.irq_mode != IrqMode::None { 2 } else { 0 };
        let cq = Sqe::new(ADMIN_CREATE_CQ, 0)
            .cdw10(IO_QID as u32 | qsize)
            .cdw11(1 | ien) // PC = 1, IEN = irq_mode
            .prp1(self.io.cq_phys);
        self.admin_cmd(cq, self.timeout_ms)?;

        // Submission queue bound to that completion queue.
        let sq = Sqe::new(ADMIN_CREATE_SQ, 0)
            .cdw10(IO_QID as u32 | qsize)
            .cdw11(1 | ((IO_QID as u32) << 16)) // PC = 1, CQID = 1
            .prp1(self.io.sq_phys);
        self.admin_cmd(sq, self.timeout_ms)?;
        self.io_ready = true;
        Ok(())
    }

    unsafe fn identify_namespace(&mut self, nsid: u32) -> Result<(), NvmeError> {
        let sqe = Sqe::new(ADMIN_IDENTIFY, nsid)
            .cdw10(0) // CNS = Identify Namespace
            .prp1(self.identify_phys);
        self.admin_cmd(sqe, self.timeout_ms)?;
        let buf = core::slice::from_raw_parts(self.identify_phys as *const u8, 4096);
        let nsze = le64(buf, 0x00);
        if nsze == 0 {
            return Err(NvmeError::NoNamespace);
        }
        let nlbaf = buf[0x19] as usize; // number of LBA formats minus one
        let flbas = buf[0x1A];
        let format = (flbas & 0x0F) as usize;
        if format > nlbaf {
            return Err(NvmeError::Unsupported);
        }
        let lbaf = le32(buf, 0x80 + format * 4);
        let ms = (lbaf & 0xFFFF) as u32;
        let lbads = ((lbaf >> 16) & 0xFF) as u32;
        if (lbads != 9 && lbads != 12) || ms != 0 {
            // The block/filesystem layer implements exactly 512-byte and
            // 4096-byte logical blocks with no metadata.  Other formats
            // (1 KiB, 2 KiB, 8 KiB, 64 KiB) are refused instead of being
            // silently truncated/misaddressed.
            return Err(NvmeError::Unsupported);
        }
        self.nsid = nsid;
        self.nsze = nsze;
        self.ncap = le64(buf, 0x08);
        self.lba_size = 1u32 << lbads;
        self.lba_format = format as u8;
        self.lba_formats = (nlbaf + 1) as u8;
        self.ns_present = true;
        Ok(())
    }

    fn check_ready(&self) -> Result<(), NvmeError> {
        if !self.present {
            return Err(NvmeError::NoDevice);
        }
        if !self.io_ready {
            return Err(NvmeError::NotReady);
        }
        if self.cfs || self.reg_read32(REG_CSTS) & CSTS_CFS != 0 {
            return Err(NvmeError::ControllerFatal);
        }
        if !self.ns_present {
            return Err(NvmeError::NoNamespace);
        }
        Ok(())
    }

    fn transfer_bytes(&self, count: u32) -> Result<usize, NvmeError> {
        if count == 0 || count > 0x1_0000 {
            return Err(NvmeError::BadRequest);
        }
        let bytes = count as u64 * self.lba_size as u64;
        if bytes > self.max_io_bytes as u64 {
            return Err(NvmeError::TooLarge);
        }
        Ok(bytes as usize)
    }

    fn check_range(&self, lba: u64, count: u32) -> Result<(), NvmeError> {
        let end = lba.checked_add(count as u64).ok_or(NvmeError::BadRequest)?;
        if end > self.nsze {
            return Err(NvmeError::LbaOutOfRange);
        }
        Ok(())
    }

    /// Build PRP1/PRP2 for up to 1 MiB. Transfers that spill past the first
    /// page use PRP2 as a second page pointer or as a PRP list page.
    unsafe fn build_prps(&mut self, addr: u64, len: usize) -> Result<(u64, u64), NvmeError> {
        if len == 0 || len > MAX_IO_BYTES || addr & 0x3 != 0 {
            return Err(NvmeError::BadRequest);
        }
        if addr
            .checked_add(len as u64)
            .map_or(true, |end| end > vmm::PHYS_MAX)
        {
            return Err(NvmeError::BadRequest);
        }
        let prp1 = addr;
        let first = PAGE - (addr & (PAGE - 1));
        if len as u64 <= first {
            return Ok((prp1, 0));
        }
        let mut current = addr + first;
        let remaining = len as u64 - first;
        if remaining <= PAGE {
            return Ok((prp1, current));
        }
        let pages = ((remaining + PAGE - 1) / PAGE) as usize;
        if pages > 512 {
            return Err(NvmeError::TooLarge);
        }
        let list = self.prp_list_phys as *mut u64;
        let mut i = 0;
        while i < pages {
            write_volatile(list.add(i), current);
            current += PAGE;
            i += 1;
        }
        fence(Ordering::SeqCst);
        Ok((prp1, self.prp_list_phys))
    }

    pub unsafe fn read(&mut self, lba: u64, count: u32, out: &mut [u8]) -> Result<(), NvmeError> {
        self.check_ready()?;
        self.check_range(lba, count)?;
        let bytes = self.transfer_bytes(count)?;
        if out.len() < bytes {
            return Err(NvmeError::BadRequest);
        }
        let (prp1, prp2) = self.build_prps(out.as_mut_ptr() as u64, bytes)?;
        let sqe = Sqe::new(NVM_READ, self.nsid)
            .cdw10(lba as u32)
            .cdw11((lba >> 32) as u32)
            .prp1(prp1)
            .prp2(prp2)
            .with_nlb(count);
        self.io_cmd(sqe)?;
        fence(Ordering::SeqCst);
        Ok(())
    }

    pub unsafe fn write(&mut self, lba: u64, count: u32, data: &[u8]) -> Result<(), NvmeError> {
        self.check_ready()?;
        self.check_range(lba, count)?;
        let bytes = self.transfer_bytes(count)?;
        if data.len() < bytes {
            return Err(NvmeError::BadRequest);
        }
        let (prp1, prp2) = self.build_prps(data.as_ptr() as u64, bytes)?;
        let sqe = Sqe::new(NVM_WRITE, self.nsid)
            .cdw10(lba as u32)
            .cdw11((lba >> 32) as u32)
            .prp1(prp1)
            .prp2(prp2)
            .with_nlb(count);
        self.io_cmd(sqe)?;
        fence(Ordering::SeqCst);
        // No cache flush here.  A write command completes when the data is in
        // the controller's write cache; durability is the caller's barrier.
        // FFS2 flushes between its data, metadata and superblock phases, so a
        // FLUSH per write only added a device round trip per block.
        Ok(())
    }

    pub unsafe fn flush(&mut self) -> Result<(), NvmeError> {
        self.check_ready()?;
        let sqe = Sqe::new(NVM_FLUSH, self.nsid);
        self.io_cmd(sqe)?;
        Ok(())
    }
}

impl Sqe {
    fn with_nlb(mut self, count: u32) -> Self {
        // CDW12[15:0] is the zero-based number of logical blocks.
        self.cdw12 = (count - 1) & 0xFFFF;
        self
    }
}

fn elapsed_ms(start: u64) -> u64 {
    let hz = crate::pit::tsc_hz().max(1);
    crate::pit::tsc().wrapping_sub(start).wrapping_mul(1000) / hz
}

/// Ring one submission queue entry and poll its completion queue, flipping
/// the phase tag when the completion queue wraps.
unsafe fn submit(
    mmio: *mut u8,
    dstrd: u32,
    qid: u16,
    q: &mut Queue,
    sqe: Sqe,
    timeout_ms: u32,
    irq_vector: Option<u8>,
) -> Result<Cqe, NvmeError> {
    if q.depth == 0 || q.sq_phys == 0 || q.cq_phys == 0 {
        return Err(NvmeError::NotReady);
    }
    let csts = read_volatile(mmio.add(REG_CSTS as usize) as *const u32);
    if csts & CSTS_CFS != 0 {
        return Err(NvmeError::ControllerFatal);
    }

    let cid = q.cid;
    q.cid = q.cid.wrapping_add(1) & 0xFFFF;
    let mut sqe = sqe;
    sqe.cdw0 = (sqe.cdw0 & 0xFFFF) | ((cid as u32) << 16);

    let sq = (q.sq_phys as *mut Sqe).add(q.sq_tail as usize);
    write_volatile(sq, sqe);
    fence(Ordering::SeqCst);

    let next = if q.sq_tail + 1 == q.depth {
        0
    } else {
        q.sq_tail + 1
    };
    let stride = 4u32 << dstrd;
    let irq_before = irq_vector.map(|v| crate::irq::count(v)).unwrap_or(0);
    let sq_db = DOORBELL_BASE + (2 * qid as u32) * stride;
    write_volatile(mmio.add(sq_db as usize) as *mut u32, next as u32);
    q.sq_tail = next;

    // A real wait: with a live MSI vector and interrupts enabled, sleep until
    // the handler runs; the CQ is still polled after every wake, so a lost
    // interrupt degrades to the old poll loop instead of hanging.
    let irq_wait = irq_vector.is_some() && crate::cpu::interrupts_enabled();
    if irq_wait {
        NVME_HLT_WAITS.fetch_add(1, Ordering::Relaxed);
    } else {
        NVME_SPIN_WAITS.fetch_add(1, Ordering::Relaxed);
    }
    let start = crate::pit::tsc();
    let mut spins: u32 = 0;
    loop {
        let cq = (q.cq_phys as *const Cqe).add(q.cq_head as usize);
        let status = read_volatile(core::ptr::addr_of!((*cq).status));
        if (status & 1) as u16 == q.phase {
            let cqe = read_volatile(cq);
            fence(Ordering::SeqCst);
            let head = if q.cq_head + 1 == q.depth {
                0
            } else {
                q.cq_head + 1
            };
            q.cq_head = head;
            if head == 0 {
                q.phase ^= 1;
            }
            let cq_db = DOORBELL_BASE + (2 * qid as u32 + 1) * stride;
            write_volatile(mmio.add(cq_db as usize) as *mut u32, head as u32);
            if let Some(vector) = irq_vector {
                let delta = crate::irq::count(vector).wrapping_sub(irq_before);
                NVME_LAST_DELTA.store(delta, Ordering::Relaxed);
                if delta == 0 {
                    NVME_POLLED_COMPLETIONS.fetch_add(1, Ordering::Relaxed);
                } else {
                    NVME_IRQ_COMPLETIONS.fetch_add(1, Ordering::Relaxed);
                }
            } else {
                NVME_POLLED_COMPLETIONS.fetch_add(1, Ordering::Relaxed);
            }
            if cqe.cid != cid {
                return Err(NvmeError::Protocol);
            }
            let sc = (cqe.status >> 1) & 0x7FFF;
            if sc != 0 {
                let sct = ((cqe.status as u32 >> 25) & 0x7) as u8;
                return Err(NvmeError::Command { sct, sc });
            }
            return Ok(cqe);
        }

        spins = spins.wrapping_add(1);
        if irq_wait {
            unsafe { crate::cpu::halt() };
        } else {
            core::hint::spin_loop();
        }
        if spins & 0x3F == 0 {
            let csts = read_volatile(mmio.add(REG_CSTS as usize) as *const u32);
            if csts & CSTS_CFS != 0 {
                return Err(NvmeError::ControllerFatal);
            }
            if elapsed_ms(start) >= timeout_ms as u64 {
                let csts = read_volatile(mmio.add(REG_CSTS as usize) as *const u32);
                if csts & CSTS_CFS != 0 {
                    return Err(NvmeError::ControllerFatal);
                }
                return Err(NvmeError::Timeout);
            }
        }
    }
}

fn find_nvme() -> Option<PciDevice> {
    // Bus 0 first: QEMU and most firmware leave the boot SSD there. Only scan
    // the remaining buses if the first pass finds no class 0x0108/0x02
    // function, because a full legacy-config scan is slow under TCG.
    if let Some(dev) = scan_nvme(0, 0) {
        return Some(dev);
    }
    scan_nvme(1, 255)
}

/// Start from a quiet function: disable PCI INTx and clear any MSI/MSI-X
/// enable bit left by firmware.  The driver later re-enables exactly one
/// MSI-X entry (or MSI message) after the controller is ready.
fn disable_pci_interrupts(dev: &PciDevice) {
    let mut command = dev.read32(0x04) as u16;
    command |= 1 << 10; // Interrupt Disable
    pci::write16(dev.bus, dev.dev, dev.func, 0x04, command);

    // The capability list is optional; status bit 4 marks it present.
    if pci::read16(dev.bus, dev.dev, dev.func, 0x06) & (1 << 4) == 0 {
        return;
    }
    let mut cap = pci::read8(dev.bus, dev.dev, dev.func, 0x34) & 0xFC;
    let mut guard = 0;
    while cap >= 0x40 && guard < 48 {
        let id = pci::read8(dev.bus, dev.dev, dev.func, cap);
        let next = pci::read8(dev.bus, dev.dev, dev.func, cap + 1) & 0xFC;
        match id {
            0x05 => {
                // MSI: clear the enable bit in Message Control.
                let ctrl = pci::read16(dev.bus, dev.dev, dev.func, cap + 2);
                pci::write16(dev.bus, dev.dev, dev.func, cap + 2, ctrl & !1);
            }
            0x11 => {
                // MSI-X: clear the enable bit in Message Control.
                let ctrl = pci::read16(dev.bus, dev.dev, dev.func, cap + 2);
                pci::write16(dev.bus, dev.dev, dev.func, cap + 2, ctrl & !0x8000);
            }
            _ => {}
        }
        if next == 0 || next == cap {
            break;
        }
        cap = next;
        guard += 1;
    }
}

fn scan_nvme(lo: u8, hi: u8) -> Option<PciDevice> {
    let mut bus = lo;
    while bus <= hi {
        let mut dev = 0u8;
        while dev < 32 {
            let mut func = 0u8;
            while func < 8 {
                let vendor = pci::read16(bus, dev, func, 0x00);
                if vendor == 0xFFFF {
                    if func == 0 {
                        break;
                    }
                    func += 1;
                    continue;
                }
                let class = pci::read8(bus, dev, func, 0x0B);
                let subclass = pci::read8(bus, dev, func, 0x0A);
                let prog_if = pci::read8(bus, dev, func, 0x09);
                if class == 0x01 && subclass == 0x08 && prog_if == 0x02 {
                    return Some(build_device(bus, dev, func, vendor));
                }
                let header = pci::read8(bus, dev, func, 0x0E);
                if func == 0 && header & 0x80 == 0 {
                    break;
                }
                func += 1;
            }
            dev += 1;
        }
        if bus == 255 {
            break;
        }
        bus += 1;
    }
    None
}

fn build_device(bus: u8, dev: u8, func: u8, vendor: u16) -> PciDevice {
    let mut d = PciDevice::empty();
    d.bus = bus;
    d.dev = dev;
    d.func = func;
    d.vendor = vendor;
    d.device = (pci::read32(bus, dev, func, 0x00) >> 16) as u16;
    d.class = pci::read8(bus, dev, func, 0x0B);
    d.subclass = pci::read8(bus, dev, func, 0x0A);
    d.prog_if = pci::read8(bus, dev, func, 0x09);
    d.header_type = pci::read8(bus, dev, func, 0x0E);
    d.irq = pci::read8(bus, dev, func, 0x3C);
    let raw = pci::read32(bus, dev, func, 0x10);
    if raw & 1 != 0 {
        // NVMe BAR0 must be a memory BAR; reject an I/O BAR without touching
        // its port address as if it were MMIO.
        return d;
    }
    d.bar[0] = (raw & 0xFFFF_FFF0) as u64;
    if (raw >> 1) & 3 == 2 {
        let upper = pci::read32(bus, dev, func, 0x14);
        d.bar[0] |= (upper as u64) << 32;
    }
    d.bar_size[0] = pci::bar_size(bus, dev, func, 0);
    d
}

fn le16(buf: &[u8], off: usize) -> u16 {
    buf[off] as u16 | ((buf[off + 1] as u16) << 8)
}

fn le32(buf: &[u8], off: usize) -> u32 {
    buf[off] as u32
        | ((buf[off + 1] as u32) << 8)
        | ((buf[off + 2] as u32) << 16)
        | ((buf[off + 3] as u32) << 24)
}

fn le64(buf: &[u8], off: usize) -> u64 {
    le32(buf, off) as u64 | ((le32(buf, off + 4) as u64) << 32)
}

fn copy_ascii(src: &[u8], dst: &mut [u8]) -> usize {
    let mut start = 0usize;
    while start < src.len() && (src[start] == b' ' || src[start] == 0) {
        start += 1;
    }
    let mut end = src.len().min(dst.len());
    while end > start && (src[end - 1] == b' ' || src[end - 1] == 0) {
        end -= 1;
    }
    let n = end - start;
    let mut i = 0;
    while i < n {
        let b = src[start + i];
        dst[i] = if (0x20..=0x7E).contains(&b) { b } else { b'.' };
        i += 1;
    }
    n
}

/// Plain spinlock: `submit` must keep interrupts enabled so an MSI can wake it
/// from `hlt`.  The interrupt handler never takes this lock.
static NVME_LOCK: SpinLock = SpinLock::new();
static mut NVME: Nvme = Nvme::empty();

/// Probe for an NVMe controller and bring it up. A missing or broken device
/// only logs one line; boot continues either way.
pub fn init() {
    let mut dev = Nvme::empty();
    let result = unsafe { dev.init() };
    match result {
        Ok(()) => {
            let info = dev.info_local();
            let irq = info.irq_kind;
            let vec = info.irq_vector;
            if info.ns_present {
                match irq {
                    2 => crate::kprintln!(
                        "  nvme: {}, serial {}, nsid 1 {} MiB x {} B LBA (MSI-X vec {:#04x}, 1 I/O queue)",
                        info.model_str(),
                        info.serial_str(),
                        info.capacity_bytes / (1024 * 1024),
                        info.lba_size,
                        vec
                    ),
                    1 => crate::kprintln!(
                        "  nvme: {}, serial {}, nsid 1 {} MiB x {} B LBA (MSI vec {:#04x}, 1 I/O queue)",
                        info.model_str(),
                        info.serial_str(),
                        info.capacity_bytes / (1024 * 1024),
                        info.lba_size,
                        vec
                    ),
                    _ => crate::kprintln!(
                        "  nvme: {}, serial {}, nsid 1 {} MiB x {} B LBA (polled, 1 I/O queue)",
                        info.model_str(),
                        info.serial_str(),
                        info.capacity_bytes / (1024 * 1024),
                        info.lba_size
                    ),
                }
            } else if irq != 0 {
                crate::kprintln!(
                    "  nvme: {}, serial {}, namespace 1 unavailable ({} vec {:#04x})",
                    info.model_str(),
                    info.serial_str(),
                    if irq == 2 { "MSI-X" } else { "MSI" },
                    vec
                );
            } else {
                crate::kprintln!(
                    "  nvme: {}, serial {}, namespace 1 unavailable (polled)",
                    info.model_str(),
                    info.serial_str()
                );
            }
            let _g = NVME_LOCK.lock();
            unsafe {
                *core::ptr::addr_of_mut!(NVME) = dev;
            }
        }
        Err(NvmeError::NoDevice) => {
            crate::kprintln!("  nvme: no NVMe controller found - NVMe storage disabled");
        }
        Err(e) => {
            crate::kprintln!(
                "  nvme: controller init failed ({}) - NVMe storage disabled",
                e.as_str()
            );
        }
    }
}

pub fn present() -> bool {
    let _g = NVME_LOCK.lock();
    unsafe { (*core::ptr::addr_of!(NVME)).present }
}

pub fn info() -> Option<NvmeInfo> {
    let _g = NVME_LOCK.lock();
    unsafe {
        let dev = &*core::ptr::addr_of!(NVME);
        if dev.present {
            Some(dev.info_local())
        } else {
            None
        }
    }
}

fn with_dev<R>(f: impl FnOnce(&mut Nvme) -> R) -> Option<R> {
    let _g = NVME_LOCK.lock();
    unsafe {
        let dev = &mut *core::ptr::addr_of_mut!(NVME);
        if dev.present {
            Some(f(dev))
        } else {
            None
        }
    }
}

/// Namespace sector size in bytes (0 when no namespace is usable).
pub fn sector_size() -> u32 {
    with_dev(|d| if d.ns_present { d.lba_size } else { 0 }).unwrap_or(0)
}

/// Namespace capacity in logical blocks.
pub fn sector_count() -> u64 {
    with_dev(|d| if d.ns_present { d.nsze } else { 0 }).unwrap_or(0)
}

/// Read one namespace block through the polled I/O queue.
pub fn read_sector(lba: u64, out: &mut [u8]) -> Result<(), NvmeError> {
    with_dev(|d| unsafe { d.read(lba, 1, out) }).unwrap_or(Err(NvmeError::NoDevice))
}

/// Write one namespace block (no cache flush; see [`write_sectors`]).
pub fn write_sector(lba: u64, data: &[u8]) -> Result<(), NvmeError> {
    with_dev(|d| unsafe { d.write(lba, 1, data) }).unwrap_or(Err(NvmeError::NoDevice))
}

/// Read a contiguous sector run with one command per controller transfer
/// (`max_io_bytes`, bounded by MDTS and the bounce window), not one command per
/// 512-byte sector.  The transfer is staged through the controller's DMA
/// bounce window because a caller's pointer is a virtual address.
pub fn read_sectors(lba: u64, count: u32, out: &mut [u8]) -> Result<(), NvmeError> {
    with_dev(|d| {
        let ss = d.lba_size.max(1) as u64;
        let cap = (d.max_io_bytes as u64 / ss).max(1).min(0x1_0000);
        let win = cap.min((d.bounce_bytes as u64 / ss).max(1)) as u32;
        let mut done = 0u32;
        while done < count {
            let n = (count - done).min(win);
            let pos = done as usize * ss as usize;
            let end = pos + n as usize * ss as usize;
            if end > out.len() || d.bounce_pa == 0 {
                return Err(NvmeError::BadRequest);
            }
            let dst = unsafe {
                core::slice::from_raw_parts_mut(d.bounce_pa as *mut u8, n as usize * ss as usize)
            };
            unsafe { d.read(lba + done as u64, n, dst)? };
            out[pos..end].copy_from_slice(dst);
            done += n;
        }
        Ok(())
    })
    .unwrap_or(Err(NvmeError::NoDevice))
}

/// Write a contiguous sector run (see [`read_sectors`]).  No cache flush is
/// issued: the filesystem's commit barriers call [`flush`] explicitly.
pub fn write_sectors(lba: u64, count: u32, data: &[u8]) -> Result<(), NvmeError> {
    with_dev(|d| {
        let ss = d.lba_size.max(1) as u64;
        let cap = (d.max_io_bytes as u64 / ss).max(1).min(0x1_0000);
        let win = cap.min((d.bounce_bytes as u64 / ss).max(1)) as u32;
        let mut done = 0u32;
        while done < count {
            let n = (count - done).min(win);
            let pos = done as usize * ss as usize;
            let end = pos + n as usize * ss as usize;
            if end > data.len() || d.bounce_pa == 0 {
                return Err(NvmeError::BadRequest);
            }
            let dst = unsafe {
                core::slice::from_raw_parts_mut(d.bounce_pa as *mut u8, n as usize * ss as usize)
            };
            dst.copy_from_slice(&data[pos..end]);
            unsafe { d.write(lba + done as u64, n, dst)? };
            done += n;
        }
        Ok(())
    })
    .unwrap_or(Err(NvmeError::NoDevice))
}

pub fn flush() -> Result<(), NvmeError> {
    with_dev(|d| unsafe { d.flush() }).unwrap_or(Err(NvmeError::NoDevice))
}

/// Reset the interrupt/completion counters shown by `nvme info`.  Called from
/// `irq reset`; the hardware and vector state are untouched.
pub fn reset_irq_stats() {
    NVME_HW_IRQ.store(0, Ordering::Relaxed);
    NVME_IRQ_COMPLETIONS.store(0, Ordering::Relaxed);
    NVME_POLLED_COMPLETIONS.store(0, Ordering::Relaxed);
    NVME_IRQ_STORMS.store(0, Ordering::Relaxed);
    NVME_LAST_DELTA.store(0, Ordering::Relaxed);
    NVME_HLT_WAITS.store(0, Ordering::Relaxed);
    NVME_SPIN_WAITS.store(0, Ordering::Relaxed);
}

fn print_info() {
    let Some(info) = info() else {
        crate::kprintln!("nvme: no NVMe controller");
        return;
    };
    crate::kprintln!("nvme info:");
    crate::kprintln!("  model:    {}", info.model_str());
    crate::kprintln!("  serial:   {}", info.serial_str());
    crate::kprintln!("  firmware: {}", info.firmware_str());
    crate::kprintln!(
        "  version:  {}.{}.{}",
        info.version >> 16,
        (info.version >> 8) & 0xFF,
        info.version & 0xFF
    );
    if info.ns_present {
        crate::kprintln!(
            "  nsid 1:   {} LBAs x {} B ({} MiB), LBA format {} of {}",
            info.nsze,
            info.lba_size,
            info.capacity_bytes / (1024 * 1024),
            info.lba_format,
            info.lba_formats
        );
    } else {
        crate::kprintln!("  nsid 1:   unavailable");
    }
    crate::kprintln!(
        "  queues:   admin {}, io {}; bar0 {:#x} ({})",
        info.admin_depth,
        info.io_depth,
        info.bar,
        if info.mapped { "mapped uncached" } else { "identity" }
    );
    match info.irq_kind {
        2 => crate::kprintln!(
            "  irq:      MSI-X vector {:#04x}; {} irq, {} polled completion(s), {} storm(s)",
            info.irq_vector,
            info.irq_completions,
            info.polled_completions,
            info.irq_storms
        ),
        1 => crate::kprintln!(
            "  irq:      MSI vector {:#04x}; {} irq, {} polled completion(s), {} storm(s)",
            info.irq_vector,
            info.irq_completions,
            info.polled_completions,
            info.irq_storms
        ),
        _ => crate::kprintln!(
            "  irq:      polled; {} irq, {} polled completion(s)",
            info.irq_completions,
            info.polled_completions
        ),
    }
    crate::kprintln!(
        "  irq wait: {} hlt, {} poll-spin; hardware irq {}",
        NVME_HLT_WAITS.load(Ordering::Relaxed),
        NVME_SPIN_WAITS.load(Ordering::Relaxed),
        NVME_HW_IRQ.load(Ordering::Relaxed)
    );
    if info.cfs {
        crate::kprintln!("  status:   controller fatal (CSTS.CFS)");
    }
}

fn print_error(op: &str, e: NvmeError) {
    match e {
        NvmeError::Command { sct, sc } => crate::kprintln!(
            "nvme: {} failed: {} (sct={} sc={:#x})",
            op,
            e.as_str(),
            sct,
            sc
        ),
        _ => crate::kprintln!("nvme: {} failed: {}", op, e.as_str()),
    }
}

fn print_dump(buf: &[u8]) {
    let len = buf.len().min(128);
    let mut off = 0;
    while off < len {
        crate::kprint!("{:08x}  ", off);
        let mut i = 0;
        while i < 16 {
            if off + i < len {
                crate::kprint!("{:02x} ", buf[off + i]);
            } else {
                crate::kprint!("   ");
            }
            i += 1;
        }
        crate::kprint!(" |");
        let mut i = 0;
        while i < 16 && off + i < len {
            let b = buf[off + i];
            let c = if (0x20..=0x7E).contains(&b) {
                b as char
            } else {
                '.'
            };
            crate::kprint!("{}", c);
            i += 1;
        }
        crate::kprintln!("|");
        off += 16;
    }
}

fn parse_u64(text: &str) -> Option<u64> {
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        text.parse::<u64>().ok()
    }
}

fn parse_u8(text: &str) -> Option<u8> {
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        u8::from_str_radix(hex, 16).ok()
    } else {
        text.parse::<u8>().ok()
    }
}

fn cmd_read(args: &[&str]) {
    let Some(lba) = args.first().copied().and_then(parse_u64) else {
        crate::kprintln!("usage: nvme read <lba> [count]");
        return;
    };
    let count = match args.get(1) {
        Some(text) => match text.parse::<u32>() {
            Ok(v) => v,
            Err(_) => {
                crate::kprintln!("nvme read: bad count '{}'", text);
                return;
            }
        },
        None => 1,
    };
    if count == 0 || count > 64 {
        crate::kprintln!("nvme read: count must be 1..64");
        return;
    }
    let Some(info) = info() else {
        crate::kprintln!("nvme: no NVMe controller");
        return;
    };
    if !info.ns_present {
        crate::kprintln!("nvme read: namespace 1 is not usable");
        return;
    }
    let bytes = match (count as u64).checked_mul(info.lba_size as u64) {
        Some(v) if v <= 64 * 1024 => v as usize,
        _ => {
            crate::kprintln!("nvme read: transfer too large");
            return;
        }
    };
    let mut buf = alloc::vec![0u8; bytes];
    match with_dev(|d| unsafe { d.read(lba, count, &mut buf) }) {
        None => crate::kprintln!("nvme: no NVMe controller"),
        Some(Ok(())) => {
            crate::kprintln!(
                "nvme: lba {} ({} block{}, {} bytes)",
                lba,
                count,
                if count == 1 { "" } else { "s" },
                bytes
            );
            print_dump(&buf);
        }
        Some(Err(e)) => print_error("read", e),
    }
}

fn cmd_write(args: &[&str]) {
    if args.len() < 2 {
        crate::kprintln!("usage: nvme write <lba> <byte>");
        return;
    }
    let Some(lba) = parse_u64(args[0]) else {
        crate::kprintln!("nvme write: bad lba '{}'", args[0]);
        return;
    };
    let Some(byte) = parse_u8(args[1]) else {
        crate::kprintln!("nvme write: bad byte '{}'", args[1]);
        return;
    };
    if lba == 0 {
        crate::kprintln!("nvme write: refusing to overwrite LBA 0");
        return;
    }
    let Some(info) = info() else {
        crate::kprintln!("nvme: no NVMe controller");
        return;
    };
    if !info.ns_present {
        crate::kprintln!("nvme write: namespace 1 is not usable");
        return;
    }
    let mut buf = alloc::vec![byte; info.lba_size as usize];
    match with_dev(|d| unsafe { d.write(lba, 1, &buf) }) {
        None => crate::kprintln!("nvme: no NVMe controller"),
        Some(Ok(())) => crate::kprintln!(
            "nvme: wrote 1 block ({:#04x} repeated) at lba {} and flushed",
            byte,
            lba
        ),
        Some(Err(e)) => print_error("write", e),
    }
}

fn cmd_selftest() {
    let Some(info) = info() else {
        crate::kprintln!("NVME SELFTEST FAILED: no NVMe controller");
        return;
    };
    if !info.ns_present {
        crate::kprintln!("NVME SELFTEST FAILED: namespace 1 unavailable");
        return;
    }
    if info.nsze < 2 || info.lba_size < 512 {
        crate::kprintln!("NVME SELFTEST FAILED: namespace 1 too small");
        return;
    }
    let mut buf = alloc::vec![0u8; info.lba_size as usize];
    match with_dev(|d| unsafe { d.read(1, 1, &mut buf) }) {
        None => crate::kprintln!("NVME SELFTEST FAILED: no NVMe controller"),
        Some(Err(e)) => match e {
            NvmeError::Command { sct, sc } => crate::kprintln!(
                "NVME SELFTEST FAILED: {} (sct={} sc={:#x})",
                e.as_str(),
                sct,
                sc
            ),
            _ => crate::kprintln!("NVME SELFTEST FAILED: {}", e.as_str()),
        },
        Some(Ok(())) => {
            if buf.len() >= SELFTEST_SIGNATURE.len()
                && &buf[..SELFTEST_SIGNATURE.len()] == SELFTEST_SIGNATURE
            {
                crate::kprintln!("NVME SELFTEST OK");
            } else {
                let got = if buf.len() >= SELFTEST_SIGNATURE.len() {
                    core::str::from_utf8(&buf[..SELFTEST_SIGNATURE.len()]).unwrap_or("?")
                } else {
                    "?"
                };
                crate::kprintln!("NVME SELFTEST FAILED: unexpected LBA 1 signature '{}'", got);
            }
        }
    }
}

fn cmd_irq(args: &[&str]) {
    match args.first().copied() {
        Some("off") => {
            let did = with_dev(|d| unsafe {
                let was = d.irq_mode != IrqMode::None;
                d.disable_irq("nvme irq off");
                was
            })
            .unwrap_or(false);
            crate::kprintln!(
                "nvme irq: {}",
                if did { "masked; polling fallback active" } else { "already polled" }
            );
        }
        Some("on") => {
            let mode = with_dev(|d| unsafe {
                d.enable_irq();
                d.irq_mode
            })
            .unwrap_or(IrqMode::None);
            match mode {
                IrqMode::None => crate::kprintln!("nvme irq: no MSI/MSI-X; still polled"),
                m => crate::kprintln!("nvme irq: {} re-enabled", m.as_str()),
            }
        }
        Some("status") | None => print_info(),
        Some(other) => {
            crate::kprintln!("nvme irq: unknown subcommand '{}'", other);
            crate::kprintln!("usage: nvme irq [on|off|status]");
        }
    }
}

/// Shell entry point, called with the arguments after `nvme`.
pub fn command(args: &[&str]) {
    match args.first().copied() {
        Some("info") => print_info(),
        Some("read") => cmd_read(&args[1..]),
        Some("write") => cmd_write(&args[1..]),
        Some("selftest") => cmd_selftest(),
        Some("irq") => cmd_irq(&args[1..]),
        Some(other) => {
            crate::kprintln!("nvme: unknown subcommand '{}'", other);
            usage();
        }
        None => usage(),
    }
}

fn usage() {
    crate::kprintln!("usage: nvme info | nvme read <lba> [count] | nvme write <lba> <byte> | nvme selftest | nvme irq [on|off|status]");
}
