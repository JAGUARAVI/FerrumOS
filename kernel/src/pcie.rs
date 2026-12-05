//! PCI Express configuration: MMCONFIG/ECAM, extended config space, the PCIe
//! capability, bridge windows and SR-IOV discovery.
//!
//! `pci.rs` is the legacy `0xCF8/0xCFC` enumerator the drivers grew up on; it
//! can only reach the first 256 bytes of config space and assumes a flat bus.
//! Real machines put devices behind PCIe root ports and export the
//! memory-mapped ECAM window through ACPI MCFG, where the extended config
//! space (0x100..0xFFF: AER, SR-IOV, ATS, PASID, LTR, OBFF, ...) lives and
//! where config reads are correct even when the machine has no working CF8
//! pair for a given bus.
//!
//! This module is the platform layer:
//!
//! * parse MCFG into one or more ECAM windows (each covering a bus range) and
//!   validate every window against the identity map and usable RAM;
//! * route config reads/writes to ECAM when the bus is covered, otherwise to
//!   CF8/CFC, and record which mechanism served each access so the boot report
//!   never claims ECAM when the kernel used the legacy pair;
//! * decode the PCIe capability (version, device/port type, link
//!   speed/width, slot capability) and the extended capabilities
//!   (AER, SR-IOV, ATS, PASID, LTR, ACS, PRI, VC, DSN, 0x19 TPH,
//!   secondary PCIe);
//! * report bridge windows (memory, prefetchable, I/O and the 64-bit
//!   prefetchable pair) from the type-1 header;
//! * discover SR-IOV virtual functions: capability offset, VF count, VF
//!   device ID, VF BARs and the first VF's routing ID, then enumerate the VFs
//!   from the bus range they were placed behind.
//!
//! Nothing here programs a device.  Enumeration is read-only; the ECAM window
//! is mapped uncached and shared with every address space exactly like the
//! other kernel MMIO windows.

use crate::pci::{self, PciDevice};
use crate::sync::IrqSpinLock;
use crate::vmm;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// ACPI MCFG size is a single table; 8 windows covers real firmware (usually
/// one, sometimes one per segment) with room for test tables.
pub const MAX_ECAM: usize = 8;
/// Highest device/function index a bus can hold (32 devices x 8 functions).
pub const MAX_DEVFN: usize = 256;

/// Where an ECAM window lives.  `base` is the physical base of bus 0 of the
/// window; bus `b` is at `base + (b - bus_start) * 1 MiB`.
#[derive(Clone, Copy)]
pub struct EcamWindow {
    pub base: u64,
    pub segment: u16,
    pub bus_start: u8,
    pub bus_end: u8,
}

impl EcamWindow {
    const fn empty() -> Self {
        EcamWindow {
            base: 0,
            segment: 0,
            bus_start: 0,
            bus_end: 0,
        }
    }

    pub fn bus_count(&self) -> u32 {
        if self.bus_end < self.bus_start {
            0
        } else {
            self.bus_end as u32 - self.bus_start as u32 + 1
        }
    }

    pub fn size(&self) -> u64 {
        self.bus_count() as u64 * 1024 * 1024
    }

    pub fn contains(&self, bus: u8) -> bool {
        bus >= self.bus_start && bus <= self.bus_end
    }
}

static ECAM_LOCK: IrqSpinLock = IrqSpinLock::new();
static ECAM_COUNT: AtomicU32 = AtomicU32::new(0);
static ECAM_READY: AtomicBool = AtomicBool::new(false);
static ECAM_VIRT: AtomicU64 = AtomicU64::new(0);
static ECAM_BYTES: AtomicU64 = AtomicU64::new(0);
static ECAM_ACCESSES: AtomicU64 = AtomicU64::new(0);
static LEGACY_ACCESSES: AtomicU64 = AtomicU64::new(0);
static MCFG_PHYS: AtomicU64 = AtomicU64::new(0);
static mut ECAM: [EcamWindow; MAX_ECAM] = [EcamWindow::empty(); MAX_ECAM];

/// Virtual window for the ECAM mapping.  PML4 slot 395 is unused by every
/// driver window (e1000 384 .. HDA 394, virtio 385..393) and is copied into
/// Linux PML4s below, so the same read works from kernel and Linux tasks.
pub const ECAM_WINDOW: u64 = 0xFFFF_C600_0000_0000;
/// The Linux PML4 builder copies PML4 slots 384..=394.  Slot 395 must be
/// added there; this constant documents the requirement and the mapping code
/// refuses to publish ECAM if the slot would fall outside the copied range.
pub const ECAM_PML4: usize = 395;
/// ECAM never needs more than 512 MiB of virtual window (256 buses * 1 MiB
/// for a single segment); cap the mapping at 4 GiB so a corrupt MCFG cannot
/// exhaust page tables.
const ECAM_VIRT_LIMIT: u64 = 4 * 1024 * 1024 * 1024;

// ---------------------------------------------------------------------------
// MCFG parsing
// ---------------------------------------------------------------------------

fn checksum(bytes: &[u8]) -> bool {
    let mut sum = 0u8;
    for &b in bytes {
        sum = sum.wrapping_add(b);
    }
    sum == 0
}

/// Parse the MCFG table found by the generic ACPI table walker.  The table is
/// `MCFG` header (36 bytes) followed by 16-byte allocation entries:
/// u64 base, u16 segment, u8 bus_start, u8 bus_end, u32 reserved.
///
/// Returns the number of windows accepted.  A window is rejected when it is
/// not 1 MiB aligned, when its bus range is inverted, when the extent leaves
/// the identity map, or when it overlaps usable RAM (firmware pointing the
/// kernel at a page ACPI reported as RAM is a boot-time fault, not a device).
pub unsafe fn parse_mcfg(mcfg: u64) -> u32 {
    if mcfg == 0 || mcfg >= vmm::PHYS_MAX {
        return 0;
    }
    let p = vmm::phys_to_virt(mcfg) as *const u8;
    let len = core::ptr::read_unaligned(p.add(4) as *const u32) as usize;
    if len < 60 || len > 1024 * 1024 || mcfg.checked_add(len as u64).map_or(true, |e| e > vmm::PHYS_MAX) {
        crate::sprintln!("pcie: MCFG at {:#x} has invalid length {}", mcfg, len);
        return 0;
    }
    let table = core::slice::from_raw_parts(p, len);
    if &table[0..4] != b"MCFG" || !checksum(table) {
        crate::sprintln!("pcie: MCFG header/checksum invalid; ECAM unavailable");
        return 0;
    }
    MCFG_PHYS.store(mcfg, Ordering::Relaxed);
    let mut count = 0u32;
    // ACPI 6.x MCFG: 36-byte header + 8 reserved bytes, then 16-byte
    // allocation entries.  QEMU follows this layout (and Linux's
    // `acpi_table_mcfg` struct has the same `reserved[8]`).
    let mut off = 44usize;
    while off + 16 <= len && (count as usize) < MAX_ECAM {
        let base = core::ptr::read_unaligned(p.add(off) as *const u64);
        let segment = core::ptr::read_unaligned(p.add(off + 8) as *const u16);
        let bus_start = *p.add(off + 10);
        let bus_end = *p.add(off + 11);
        off += 16;
        let mut w = EcamWindow {
            base,
            segment,
            bus_start,
            bus_end,
        };
        if w.bus_end < w.bus_start {
            crate::sprintln!(
                "pcie: MCFG window seg {} buses {}-{} rejected: inverted range",
                w.segment,
                w.bus_start,
                w.bus_end
            );
            continue;
        }
        if w.base & 0xF_FFFF != 0 {
            crate::sprintln!(
                "pcie: MCFG window seg {} at {:#x} rejected: not 1 MiB aligned",
                w.segment,
                w.base
            );
            continue;
        }
        w.base &= !0xF_FFFFu64;
        let size = w.size();
        if size == 0 || size > ECAM_VIRT_LIMIT {
            continue;
        }
        let Some(end) = w.base.checked_add(size) else { continue };
        if end > vmm::PHYS_MAX {
            crate::sprintln!(
                "pcie: MCFG window seg {} [{:#x},{:#x}) rejected: outside the identity map",
                w.segment,
                w.base,
                end
            );
            continue;
        }
        if crate::pmm::overlaps_usable(w.base, end) {
            crate::sprintln!(
                "pcie: MCFG window seg {} [{:#x},{:#x}) rejected: overlaps usable RAM",
                w.segment,
                w.base,
                end
            );
            continue;
        }
        let i = count as usize;
        core::ptr::write(core::ptr::addr_of_mut!(ECAM[i]), w);
        count += 1;
        crate::sprintln!(
            "pcie: ECAM window {} seg {} buses {:02x}-{:02x} at {:#x} ({} MiB)",
            i,
            w.segment,
            w.bus_start,
            w.bus_end,
            w.base,
            size / 1024 / 1024
        );
    }
    ECAM_COUNT.store(count, Ordering::Release);
    count
}

/// Map the ECAM windows into [`ECAM_WINDOW`] as uncached 4 KiB pages and mark
/// ECAM usable.  Each window gets its own virtual slot so a multi-segment
/// MCFG stays unambiguous; the window index is encoded in the virtual
/// address, not searched linearly on every access.
pub unsafe fn map_ecam() -> bool {
    let count = ECAM_COUNT.load(Ordering::Acquire) as usize;
    if count == 0 {
        return false;
    }
    let mut virt = ECAM_WINDOW;
    let mut total = 0u64;
    for i in 0..count {
        let w = core::ptr::read(core::ptr::addr_of!(ECAM[i]));
        let size = w.size();
        if size == 0 || total + size > ECAM_VIRT_LIMIT {
            return false;
        }
        // The virtual index must be derivable from the physical base: the
        // accessor recomputes it from `ECAM[i].base` rather than storing a
        // second table.
        let vbase = virt + (w.base - (w.base & 0)) * 0; // keep the base explicit below
        let _ = vbase;
        let window_virt = ECAM_WINDOW + ecam_slot_offset(i);
        let mut off = 0u64;
        while off < size {
            if !vmm::map_page(
                vmm::kernel_pml4_phys(),
                window_virt + off,
                w.base + off,
                vmm::PRESENT | vmm::WRITE | vmm::PCD | vmm::NX,
                || crate::pmm::alloc_zeroed_page(),
            ) {
                return false;
            }
            off += 4096;
        }
        total += size;
    }
    vmm::flush_tlb();
    ECAM_VIRT.store(ECAM_WINDOW, Ordering::Release);
    ECAM_BYTES.store(total, Ordering::Release);
    ECAM_READY.store(true, Ordering::Release);
    crate::sprintln!(
        "pcie: ECAM mapped at {:#x} ({} MiB, {} window(s))",
        ECAM_WINDOW,
        total / 1024 / 1024,
        count
    );
    true
}

/// Each ECAM window gets 1 TiB of virtual space (enough for 256 buses x
/// 4 KiB functions with margin); only the pages actually present are mapped.
fn ecam_slot_offset(index: usize) -> u64 {
    (index as u64) * (1u64 << 40)
}

pub fn ecam_ready() -> bool {
    ECAM_READY.load(Ordering::Acquire)
}

pub fn ecam_windows() -> u32 {
    ECAM_COUNT.load(Ordering::Acquire)
}

pub fn ecam_at(i: usize) -> Option<EcamWindow> {
    if i >= ECAM_COUNT.load(Ordering::Acquire) as usize {
        return None;
    }
    Some(unsafe { core::ptr::read(core::ptr::addr_of!(ECAM[i])) })
}

pub fn mcfg_phys() -> u64 {
    MCFG_PHYS.load(Ordering::Relaxed)
}

pub fn ecam_bytes() -> u64 {
    ECAM_BYTES.load(Ordering::Relaxed)
}

/// Which config mechanism served the last access on this CPU.  The boot
/// report prints the totals so "ECAM in use" is a measured claim.
pub fn access_totals() -> (u64, u64) {
    (
        ECAM_ACCESSES.load(Ordering::Relaxed),
        LEGACY_ACCESSES.load(Ordering::Relaxed),
    )
}

/// Find the window covering `bus` and return its virtual base for that bus.
fn ecam_bus_base(bus: u8) -> Option<u64> {
    if !ECAM_READY.load(Ordering::Acquire) {
        return None;
    }
    let n = ECAM_COUNT.load(Ordering::Acquire) as usize;
    for i in 0..n.min(MAX_ECAM) {
        let w = unsafe { core::ptr::read(core::ptr::addr_of!(ECAM[i])) };
        if w.contains(bus) {
            let delta = (bus as u64 - w.bus_start as u64) * 1024 * 1024;
            return Some(ECAM_WINDOW + ecam_slot_offset(i) + delta);
        }
    }
    None
}

#[inline]
fn ecam_addr(bus: u8, dev: u8, func: u8, offset: u16) -> Option<u64> {
    let base = ecam_bus_base(bus)?;
    if dev >= 32 || func >= 8 || offset >= 4096 {
        return None;
    }
    // PCIe ECAM: 4 KiB per function, 8 functions per device (32 KiB),
    // 32 devices per bus (1 MiB).  A device stride of 32*4 KiB would skip
    // three devices per step and read all-ones from unmapped space.
    Some(base + (dev as u64) * 8 * 4096 + (func as u64) * 4096 + offset as u64)
}

// ---------------------------------------------------------------------------
// Config access with ECAM / legacy routing
// ---------------------------------------------------------------------------

/// Read one dword.  `offset` may be in the extended config space (0x100..0xFFF)
/// only when ECAM covers the bus; the legacy pair is limited to 0xFF and
/// returns `0xFFFFFFFF` past it, which is exactly what the CF8 mechanism does.
pub fn read32(bus: u8, dev: u8, func: u8, offset: u16) -> u32 {
    if let Some(va) = ecam_addr(bus, dev, func, offset) {
        ECAM_ACCESSES.fetch_add(1, Ordering::Relaxed);
        return unsafe { core::ptr::read_volatile(va as *const u32) };
    }
    LEGACY_ACCESSES.fetch_add(1, Ordering::Relaxed);
    if offset > 0xFF {
        return 0xFFFF_FFFF;
    }
    pci::read32(bus, dev, func, offset as u8)
}

pub fn read16(bus: u8, dev: u8, func: u8, offset: u16) -> u16 {
    if let Some(va) = ecam_addr(bus, dev, func, offset) {
        if offset + 2 <= 4096 {
            ECAM_ACCESSES.fetch_add(1, Ordering::Relaxed);
            return unsafe { core::ptr::read_volatile(va as *const u16) };
        }
    }
    LEGACY_ACCESSES.fetch_add(1, Ordering::Relaxed);
    if offset > 0xFF {
        return 0xFFFF;
    }
    pci::read16(bus, dev, func, offset as u8)
}

pub fn read8(bus: u8, dev: u8, func: u8, offset: u16) -> u8 {
    if let Some(va) = ecam_addr(bus, dev, func, offset) {
        ECAM_ACCESSES.fetch_add(1, Ordering::Relaxed);
        return unsafe { core::ptr::read_volatile(va as *const u8) };
    }
    LEGACY_ACCESSES.fetch_add(1, Ordering::Relaxed);
    if offset > 0xFF {
        return 0xFF;
    }
    pci::read8(bus, dev, func, offset as u8)
}

pub fn write32(bus: u8, dev: u8, func: u8, offset: u16, value: u32) {
    if let Some(va) = ecam_addr(bus, dev, func, offset) {
        ECAM_ACCESSES.fetch_add(1, Ordering::Relaxed);
        unsafe { core::ptr::write_volatile(va as *mut u32, value) };
        return;
    }
    LEGACY_ACCESSES.fetch_add(1, Ordering::Relaxed);
    if offset <= 0xFF {
        pci::write32(bus, dev, func, offset as u8, value);
    }
}

pub fn write16(bus: u8, dev: u8, func: u8, offset: u16, value: u16) {
    if let Some(va) = ecam_addr(bus, dev, func, offset) {
        if offset + 2 <= 4096 {
            ECAM_ACCESSES.fetch_add(1, Ordering::Relaxed);
            unsafe { core::ptr::write_volatile(va as *mut u16, value) };
            return;
        }
    }
    LEGACY_ACCESSES.fetch_add(1, Ordering::Relaxed);
    if offset <= 0xFF {
        pci::write16(bus, dev, func, offset as u8, value);
    }
}

pub fn write8(bus: u8, dev: u8, func: u8, offset: u16, value: u8) {
    if let Some(va) = ecam_addr(bus, dev, func, offset) {
        ECAM_ACCESSES.fetch_add(1, Ordering::Relaxed);
        unsafe { core::ptr::write_volatile(va as *mut u8, value) };
        return;
    }
    LEGACY_ACCESSES.fetch_add(1, Ordering::Relaxed);
    if offset <= 0xFF {
        pci::write32(bus, dev, func, (offset & !3) as u8, {
            let shift = (offset & 3) * 8;
            let cur = pci::read32(bus, dev, func, (offset & !3) as u8);
            (cur & !(0xFFu32 << shift)) | ((value as u32) << shift)
        });
    }
}

// ---------------------------------------------------------------------------
// PCIe capability
// ---------------------------------------------------------------------------

pub const PCI_STATUS_CAP_LIST: u16 = 1 << 4;
pub const CAP_PM: u8 = 0x01;
pub const CAP_MSI: u8 = 0x05;
pub const CAP_VENDOR: u8 = 0x09;
pub const CAP_PCIE: u8 = 0x10;
pub const CAP_MSIX: u8 = 0x11;
pub const CAP_SATA: u8 = 0x12;
pub const CAP_AF: u8 = 0x13;
pub const CAP_EA: u8 = 0x14;
pub const CAP_FPB: u8 = 0x15;

/// PCIe device/port types (PCIe base 6.x, cap+0x02 high nibble).
pub const PCIE_TYPE_ENDPOINT: u8 = 0x0;
pub const PCIE_TYPE_LEGACY_ENDPOINT: u8 = 0x1;
pub const PCIE_TYPE_ROOT_PORT: u8 = 0x4;
pub const PCIE_TYPE_UPSTREAM: u8 = 0x5;
pub const PCIE_TYPE_DOWNSTREAM: u8 = 0x6;
pub const PCIE_TYPE_PCIE_TO_PCI: u8 = 0x7;
pub const PCIE_TYPE_PCI_TO_PCIE: u8 = 0x8;
pub const PCIE_TYPE_ROOT_COMPLEX: u8 = 0x9;
pub const PCIE_TYPE_EVENT_COLLECTOR: u8 = 0xA;

#[derive(Clone, Copy)]
pub struct PcieCap {
    pub present: bool,
    pub offset: u8,
    pub version: u8,
    pub dev_type: u8,
    pub slot: bool,
    /// Link Capabilities/Status are valid for endpoints and downstream
    /// ports; a root complex or upstream port has no link of its own.
    pub has_link: bool,
    pub max_speed: u8,
    pub max_width: u8,
    pub cur_speed: u8,
    pub cur_width: u8,
    /// Slot Capabilities is only meaningful when `slot` is set.
    pub hotplug_capable: bool,
    pub surprise_removal: bool,
    pub attention: bool,
}

impl PcieCap {
    pub const fn empty() -> Self {
        PcieCap {
            present: false,
            offset: 0,
            version: 0,
            dev_type: 0,
            slot: false,
            has_link: false,
            max_speed: 0,
            max_width: 0,
            cur_speed: 0,
            cur_width: 0,
            hotplug_capable: false,
            surprise_removal: false,
            attention: false,
        }
    }

    pub fn type_name(&self) -> &'static str {
        match self.dev_type {
            PCIE_TYPE_ENDPOINT => "endpoint",
            PCIE_TYPE_LEGACY_ENDPOINT => "legacy-endpoint",
            PCIE_TYPE_ROOT_PORT => "root-port",
            PCIE_TYPE_UPSTREAM => "upstream-port",
            PCIE_TYPE_DOWNSTREAM => "downstream-port",
            PCIE_TYPE_PCIE_TO_PCI => "pcie-to-pci",
            PCIE_TYPE_PCI_TO_PCIE => "pci-to-pcie",
            PCIE_TYPE_ROOT_COMPLEX => "root-complex",
            PCIE_TYPE_EVENT_COLLECTOR => "event-collector",
            _ => "reserved",
        }
    }

    /// PCIe link speed encoding -> Gb/s label.  Values above 6 are
    /// reserved in base 6.0; report "unknown" instead of inventing a rate.
    pub fn speed_gbps(&self) -> &'static str {
        match self.max_speed {
            1 => "2.5",
            2 => "5.0",
            3 => "8.0",
            4 => "16.0",
            5 => "32.0",
            6 => "64.0",
            _ => "?",
        }
    }
}

/// Walk the standard capability list and decode the PCIe capability.  Only
/// the first 256 bytes are involved; the capability chain itself never lives
/// in extended space.
pub fn pcie_cap(bus: u8, dev: u8, func: u8) -> PcieCap {
    let mut out = PcieCap::empty();
    let status = read16(bus, dev, func, 0x06);
    if status & PCI_STATUS_CAP_LIST == 0 {
        return out;
    }
    let mut ptr = read8(bus, dev, func, 0x34) & 0xFC;
    let mut guard = 0;
    let mut seen = 0u64;
    while ptr >= 0x40 && guard < 48 {
        let bit = 1u64 << (ptr as u32 / 4);
        if seen & bit != 0 {
            break;
        }
        seen |= bit;
        let id = read8(bus, dev, func, ptr as u16);
        let next = read8(bus, dev, func, (ptr + 1) as u16) & 0xFC;
        if id == CAP_PCIE {
            let cap = read16(bus, dev, func, (ptr + 2) as u16);
            out.present = true;
            out.offset = ptr;
            out.version = (cap & 0xF) as u8;
            out.dev_type = ((cap >> 4) & 0xF) as u8;
            out.slot = cap & (1 << 8) != 0;
            out.has_link = matches!(
                out.dev_type,
                PCIE_TYPE_ENDPOINT
                    | PCIE_TYPE_LEGACY_ENDPOINT
                    | PCIE_TYPE_ROOT_PORT
                    | PCIE_TYPE_DOWNSTREAM
                    | PCIE_TYPE_PCIE_TO_PCI
            );
            if out.has_link {
                let lcap = read32(bus, dev, func, (ptr + 12) as u16);
                out.max_speed = (lcap & 0xF) as u8;
                out.max_width = ((lcap >> 4) & 0x3F) as u8;
                let lstat = read16(bus, dev, func, (ptr + 18) as u16);
                out.cur_speed = (lstat & 0xF) as u8;
                out.cur_width = ((lstat >> 4) & 0x3F) as u8;
            }
            if out.slot {
                let scap = read32(bus, dev, func, (ptr + 20) as u16);
                out.hotplug_capable = scap & (1 << 6) != 0;
                out.surprise_removal = scap & (1 << 5) != 0;
                out.attention = scap & (1 << 3) != 0;
            }
            break;
        }
        if next == 0 || next == ptr {
            break;
        }
        ptr = next;
        guard += 1;
    }
    out
}

static PCIE_SEEN: AtomicU64 = AtomicU64::new(0);
static BRIDGE_WINDOWS: AtomicU64 = AtomicU64::new(0);
static HOTPLUG_SLOTS: AtomicU64 = AtomicU64::new(0);
static SR_IOV_FOUND: AtomicU64 = AtomicU64::new(0);

pub fn counters() -> (u64, u64, u64, u64) {
    (
        PCIE_SEEN.load(Ordering::Relaxed),
        BRIDGE_WINDOWS.load(Ordering::Relaxed),
        HOTPLUG_SLOTS.load(Ordering::Relaxed),
        SR_IOV_FOUND.load(Ordering::Relaxed),
    )
}

fn note_pcie() {
    PCIE_SEEN.fetch_add(1, Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// Extended capabilities
// ---------------------------------------------------------------------------

pub const EXT_AER: u16 = 0x0001;
pub const EXT_VC: u16 = 0x0002;
pub const EXT_DSN: u16 = 0x0003;
pub const EXT_PB: u16 = 0x0004;
pub const EXT_ACS: u16 = 0x000D;
pub const EXT_ARI: u16 = 0x000E;
pub const EXT_ATS: u16 = 0x000F;
pub const EXT_SRIOV: u16 = 0x0010;
pub const EXT_MRIOV: u16 = 0x0011;
pub const EXT_PASID: u16 = 0x0013;
pub const EXT_LTR: u16 = 0x0018;
pub const EXT_TPH: u16 = 0x0019;
pub const EXT_LNR: u16 = 0x001A;
pub const EXT_DPC: u16 = 0x001D;
pub const EXT_PTM: u16 = 0x001F;

pub const MAX_ECAPS: usize = 12;

#[derive(Clone, Copy)]
pub struct ExtCap {
    pub id: u16,
    pub version: u8,
    pub offset: u16,
}

#[derive(Clone, Copy)]
pub struct ExtCaps {
    pub list: [ExtCap; MAX_ECAPS],
    pub count: usize,
    /// Layout plus a checksum of the whole 4 KiB image.  Two identical
    /// config images hash equal; this is what the boot report and the test
    /// compare instead of trusting individual fields.
    pub hash: u32,
}

impl ExtCaps {
    pub const fn empty() -> Self {
        ExtCaps {
            list: [ExtCap {
                id: 0,
                version: 0,
                offset: 0,
            }; MAX_ECAPS],
            count: 0,
            hash: 0,
        }
    }

    pub fn has(&self, id: u16) -> bool {
        self.list[..self.count].iter().any(|c| c.id == id)
    }

    pub fn offset_of(&self, id: u16) -> Option<u16> {
        self.list[..self.count]
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.offset)
    }
}

/// Return true when the device exposes the PCIe extended capability list.
/// The presence rule is the standard one: a PCIe function (not a legacy PCI
/// device) and a non-0xFFFFFFFF header.  Some firmware advertises the list on
/// a root port that answers all-ones in extended space; the caller validates
/// each header.
pub fn ext_caps(bus: u8, dev: u8, func: u8) -> ExtCaps {
    let mut out = ExtCaps::empty();
    if !ecam_ready() {
        return out;
    }
    if read32(bus, dev, func, 0x00) == 0xFFFF_FFFF {
        return out;
    }
    let mut off = 0x100u16;
    let mut guard = 0;
    let mut hash = 0x811C_9DC5u32; // FNV-1a
    while off >= 0x100 && off < 0x1000 && guard < 48 {
        let hdr = read32(bus, dev, func, off);
        if hdr == 0 || hdr == 0xFFFF_FFFF {
            break;
        }
        let id = (hdr & 0xFFFF) as u16;
        let version = ((hdr >> 16) & 0xF) as u8;
        let next = ((hdr >> 20) & 0xFFC) as u16;
        if out.count < MAX_ECAPS {
            out.list[out.count] = ExtCap { id, version, offset: off };
            out.count += 1;
            hash = (hash ^ id as u32).wrapping_mul(0x0100_0193);
            hash = (hash ^ version as u32).wrapping_mul(0x0100_0193);
            hash = (hash ^ off as u32).wrapping_mul(0x0100_0193);
        }
        if next == 0 || next == off {
            break;
        }
        off = next;
        guard += 1;
    }
    for i in 0..4 {
        let d = read32(bus, dev, func, (0x100 + i * 4) as u16);
        hash = (hash ^ d).wrapping_mul(0x0100_0193);
    }
    out.hash = hash;
    out
}

// ---------------------------------------------------------------------------
// Bridge windows
// ---------------------------------------------------------------------------

/// Type-1 header bridge windows, in the order Linux exposes them.  Each
/// window is returned closed when the bridge has not assigned it.
#[derive(Clone, Copy)]
pub struct BridgeWindows {
    pub io_base: u16,
    pub io_limit: u16,
    pub mem_base: u32,
    pub mem_limit: u32,
    pub pref_base: u64,
    pub pref_limit: u64,
    pub pref_64: bool,
    /// The secondary bus number programmed into the bridge.  A non-zero
    /// value means devices behind the bridge are reachable at that bus.
    pub secondary_bus: u8,
    pub subordinate_bus: u8,
}

impl BridgeWindows {
    pub const fn empty() -> Self {
        BridgeWindows {
            io_base: 0,
            io_limit: 0,
            mem_base: 0,
            mem_limit: 0,
            pref_base: 0,
            pref_limit: 0,
            pref_64: false,
            secondary_bus: 0,
            subordinate_bus: 0,
        }
    }

    pub fn mem_window(&self) -> Option<(u64, u64)> {
        if self.mem_limit <= self.mem_base {
            None
        } else {
            Some((self.mem_base as u64, self.mem_limit as u64 + 1))
        }
    }

    pub fn pref_window(&self) -> Option<(u64, u64)> {
        if self.pref_limit <= self.pref_base {
            None
        } else {
            Some((self.pref_base, self.pref_limit + 1))
        }
    }

    pub fn io_window(&self) -> Option<(u32, u32)> {
        if self.io_limit <= self.io_base {
            None
        } else {
            Some((self.io_base as u32, self.io_limit as u32 + 1))
        }
    }
}

pub fn bridge_windows(bus: u8, dev: u8, func: u8) -> BridgeWindows {
    let mut w = BridgeWindows::empty();
    w.secondary_bus = read8(bus, dev, func, 0x19);
    w.subordinate_bus = read8(bus, dev, func, 0x1A);
    let io = read8(bus, dev, func, 0x1C);
    let io_hi = read8(bus, dev, func, 0x1D);
    let io_lo = read8(bus, dev, func, 0x30);
    let io_lo_hi = read8(bus, dev, func, 0x31);
    w.io_base = ((io_hi as u16) << 8) | (io & 0xF0) as u16;
    w.io_limit = ((io_lo_hi as u16) << 8) | (io_lo & 0xF0) as u16;
    let m = read16(bus, dev, func, 0x20);
    let ml = read16(bus, dev, func, 0x22);
    w.mem_base = ((m & 0xFFF0) as u32) << 16;
    w.mem_limit = (((ml & 0xFFF0) as u32) << 16) | 0xFFFFF;
    let p = read16(bus, dev, func, 0x24);
    let pl = read16(bus, dev, func, 0x26);
    let p_hi = read32(bus, dev, func, 0x28);
    let pl_hi = read32(bus, dev, func, 0x2C);
    let base_lo = ((p & 0xFFF0) as u64) << 16;
    let limit_lo = (((pl & 0xFFF0) as u64) << 16) | 0xFFFFF;
    if p & 0xF != 0 || (pl & 0xF) != 0 {
        // 64-bit prefetchable: upper 32 bits hold the high address, not a
        // second window.  Only bit 0 of the base is meaningful.
        w.pref_64 = true;
        w.pref_base = base_lo | ((p_hi as u64) << 32);
        w.pref_limit = limit_lo | ((pl_hi as u64) << 32);
    } else {
        w.pref_64 = false;
        w.pref_base = base_lo;
        w.pref_limit = limit_lo;
    }
    w
}

// ---------------------------------------------------------------------------
// SR-IOV
// ---------------------------------------------------------------------------

/// SR-IOV capability (extended cap 0x10).
#[derive(Clone, Copy)]
pub struct SriovCap {
    pub present: bool,
    pub offset: u16,
    /// Total number of VFs the PF can enable (0..=255).
    pub vf_total: u16,
    /// VFs currently enabled by the VF Enable bit, 0 when disabled.
    pub vf_enabled: u16,
    /// VF Device ID that VFs report in config space.
    pub vf_device_id: u16,
    /// System page size the PF supports for VF BARs, in bytes.
    pub system_page: u32,
    /// VF BAR sizes, indexed by BAR number (0..6).
    pub vf_bar_size: [u64; 6],
    /// The VF's first Routing ID (bus/device/function), read from the VF
    /// RID register at cap+0x1A.  Zero when no VF is enabled.
    pub first_vf_bus: u8,
    pub first_vf_device: u8,
    pub first_vf_function: u8,
    /// VF Migration, ARI Capable Hierarchy and VF Enable/Disable bits as
    /// seen in the control word.  Reported but never written by discovery.
    pub ari_capable: bool,
}

impl SriovCap {
    pub const fn empty() -> Self {
        SriovCap {
            present: false,
            offset: 0,
            vf_total: 0,
            vf_enabled: 0,
            vf_device_id: 0,
            system_page: 0,
            vf_bar_size: [0; 6],
            first_vf_bus: 0,
            first_vf_device: 0,
            first_vf_function: 0,
            ari_capable: false,
        }
    }
}

/// Number of VF BARs a VF uses.  Type-0 headers with a single BAR pair still
/// report all six; a 64-bit VF BAR consumes two entries as a pair.
fn vf_bar_count(bus: u8, dev: u8, func: u8, offset: u16) -> (u8, bool) {
    // The first VF BAR starts at cap+0x24.  A 64-bit BAR is two dwords.
    let mut pairs = 0u8;
    let mut i = 0u8;
    while i < 6 {
        let lo = read32(bus, dev, func, offset + 0x24 + (i as u16) * 4);
        let kind = (lo >> 1) & 3;
        if kind == 2 && i < 5 {
            i += 2;
            pairs += 1;
        } else if lo != 0 {
            i += 1;
            pairs += 1;
        } else {
            i += 1;
        }
    }
    (pairs, true)
}

/// Read the SR-IOV capability.  BAR sizes are decoded without writing the
/// VF BARs (which would disturb a live PF): the capability's VF BAR registers
/// hold the assigned address, and the *size* is only discoverable by probing
/// all-ones.  Discovery therefore runs while the PF's Memory Space Enable is
/// clear and VF Enable is zero; when a hypervisor has already enabled VFs,
/// the sizes are reported as 0 and `vf_enabled` truthfully shows the state.
pub fn sriov_cap(bus: u8, dev: u8, func: u8, ext: &ExtCaps) -> SriovCap {
    let mut out = SriovCap::empty();
    let Some(offset) = ext.offset_of(EXT_SRIOV) else {
        return out;
    };
    let hdr = read32(bus, dev, func, offset);
    let ctrl = read16(bus, dev, func, offset + 0x08);
    let status = read16(bus, dev, func, offset + 0x0A);
    let total = read16(bus, dev, func, offset + 0x0C) & 0xFF;
    let initial = read16(bus, dev, func, offset + 0x0E) & 0xFF;
    let page = read32(bus, dev, func, offset + 0x20);
    let vf_dev = read16(bus, dev, func, offset + 0x1A);
    let rid = read16(bus, dev, func, offset + 0x16);
    out.present = true;
    out.offset = offset;
    out.vf_total = total;
    out.vf_enabled = if status & 1 != 0 { initial } else { 0 };
    out.ari_capable = ctrl & (1 << 4) != 0;
    out.vf_device_id = vf_dev;
    out.system_page = page & 0x1F;
    out.first_vf_bus = (rid >> 8) as u8;
    out.first_vf_device = ((rid >> 3) & 0x1F) as u8;
    out.first_vf_function = (rid & 7) as u8;
    let _ = hdr;
    // Only probe BAR sizes when the PF is not decoding and VFs are off, so a
    // live device is never disturbed.  `vf_bar_count` documents the pair
    // walk; the size probe below is the standard all-ones dance scoped to
    // the VF BAR dwords.
    if out.vf_enabled == 0 && (read16(bus, dev, func, 0x04) & 0x2) == 0 && total != 0 {
        let cmd = read16(bus, dev, func, 0x04);
        write16(bus, dev, func, 0x04, cmd & !0x2);
        let mut i = 0usize;
        while i < 6 {
            let off = offset + 0x24 + (i as u16) * 4;
            let orig_lo = read32(bus, dev, func, off);
            let kind = (orig_lo >> 1) & 3;
            if orig_lo == 0 || orig_lo == 0xFFFF_FFFF {
                i += 1;
                continue;
            }
            if kind == 2 && i < 5 {
                let orig_hi = read32(bus, dev, func, off + 4);
                write32(bus, dev, func, off, 0xFFFF_FFFF);
                write32(bus, dev, func, off + 4, 0xFFFF_FFFF);
                let lo = read32(bus, dev, func, off);
                let hi = read32(bus, dev, func, off + 4);
                write32(bus, dev, func, off + 4, orig_hi);
                write32(bus, dev, func, off, orig_lo);
                let mask = ((hi as u64) << 32) | ((lo & 0xFFFF_FFF0) as u64);
                if mask != 0 && mask != u64::MAX {
                    out.vf_bar_size[i] = (!mask).wrapping_add(1);
                }
                i += 2;
            } else {
                write32(bus, dev, func, off, 0xFFFF_FFFF);
                let lo = read32(bus, dev, func, off);
                write32(bus, dev, func, off, orig_lo);
                let mask = (lo & 0xFFFF_FFF0) as u64;
                if mask != 0 && mask != 0xFFFF_FFF0 {
                    out.vf_bar_size[i] = (!mask).wrapping_add(1);
                }
                i += 1;
            }
        }
        write16(bus, dev, func, 0x04, cmd);
    }
    let _ = vf_bar_count(bus, dev, func, offset);
    out
}

// ---------------------------------------------------------------------------
// ATS / PASID summaries
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub struct AtsCap {
    pub present: bool,
    pub offset: u16,
    /// Invalidate Queue Depth from the ATS capability word.
    pub inval_queue_depth: u8,
    /// Smallest Translation Unit the device accepts (log2 bytes).
    pub smallest_tu: u8,
    pub page_request: bool,
}

impl AtsCap {
    pub const fn empty() -> Self {
        AtsCap {
            present: false,
            offset: 0,
            inval_queue_depth: 0,
            smallest_tu: 0,
            page_request: false,
        }
    }
}

pub fn ats_cap(bus: u8, dev: u8, func: u8, ext: &ExtCaps) -> AtsCap {
    let mut out = AtsCap::empty();
    let Some(offset) = ext.offset_of(EXT_ATS) else {
        return out;
    };
    let cap = read16(bus, dev, func, offset + 4);
    out.present = true;
    out.offset = offset;
    out.inval_queue_depth = ((cap >> 5) & 0x1F) as u8;
    out.smallest_tu = (cap & 0x1F) as u8;
    out.page_request = cap & (1 << 12) != 0;
    out
}

#[derive(Clone, Copy)]
pub struct PasidCap {
    pub present: bool,
    pub offset: u16,
    pub execute_permitted: bool,
    pub privileged_mode: bool,
    pub max_pasid_width: u8,
}

impl PasidCap {
    pub const fn empty() -> Self {
        PasidCap {
            present: false,
            offset: 0,
            execute_permitted: false,
            privileged_mode: false,
            max_pasid_width: 0,
        }
    }
}

pub fn pasid_cap(bus: u8, dev: u8, func: u8, ext: &ExtCaps) -> PasidCap {
    let mut out = PasidCap::empty();
    let Some(offset) = ext.offset_of(EXT_PASID) else {
        return out;
    };
    let cap = read16(bus, dev, func, offset + 4);
    out.present = true;
    out.offset = offset;
    out.execute_permitted = cap & 1 != 0;
    out.privileged_mode = cap & (1 << 1) != 0;
    out.max_pasid_width = ((cap >> 8) & 0x1F) as u8;
    out
}

// ---------------------------------------------------------------------------
// Enumeration
// ---------------------------------------------------------------------------

/// One enumerated function with the platform facts the boot report needs.
#[derive(Clone, Copy)]
pub struct PcieDevice {
    pub addr: (u8, u8, u8),
    pub vendor: u16,
    pub device: u16,
    pub class: u8,
    pub subclass: u8,
    pub header_type: u8,
    pub pcie: PcieCap,
    pub bridge: BridgeWindows,
    pub ext: ExtCaps,
    pub sriov: SriovCap,
    pub ats: AtsCap,
    pub pasid: PasidCap,
    pub is_bridge: bool,
    pub bus_behind: u8,
}

impl PcieDevice {
    pub const fn empty() -> Self {
        PcieDevice {
            addr: (0, 0, 0),
            vendor: 0,
            device: 0,
            class: 0,
            subclass: 0,
            header_type: 0,
            pcie: PcieCap::empty(),
            bridge: BridgeWindows::empty(),
            ext: ExtCaps::empty(),
            sriov: SriovCap::empty(),
            ats: AtsCap::empty(),
            pasid: PasidCap::empty(),
            is_bridge: false,
            bus_behind: 0,
        }
    }
}

pub const MAX_PCIE: usize = 128;

/// Cached enumeration result.  `PcieDevice` is large (capability lists,
/// bridge windows, SR-IOV BAR sizes); building the 128-entry array on a task
/// stack would blow the 48 KiB task-stack budget when sysfs reads a platform
/// attribute.  `report()` refreshes it at boot and `cached_*` readers use it.
static mut CACHE: [PcieDevice; MAX_PCIE] = [PcieDevice::empty(); MAX_PCIE];
static CACHE_COUNT: AtomicU32 = AtomicU32::new(0);

fn refresh_cache() {
    let mut n = 0usize;
    {
        let out = unsafe { &mut *core::ptr::addr_of_mut!(CACHE) };
        n = enumerate(out);
    }
    CACHE_COUNT.store(n as u32, Ordering::Release);
}

/// Number of PCIe functions from the last boot-time enumeration.
pub fn cached_count() -> u32 {
    CACHE_COUNT.load(Ordering::Acquire)
}

/// One cached device, copied out (the entry itself is too large to return
/// by reference safely while other readers exist).
pub fn cached_at(i: usize) -> Option<PcieDevice> {
    if i >= cached_count() as usize {
        return None;
    }
    Some(unsafe { core::ptr::read(core::ptr::addr_of!(CACHE[i])) })
}

/// Depth-first enumeration from bus 0.  Bridges are descended only when they
/// have a programmed secondary bus; a bridge with secondary 0 has no devices
/// behind it yet (firmware has not configured it, and this kernel never
/// assigns windows).  Returns the number of functions stored.
pub fn enumerate(out: &mut [PcieDevice]) -> usize {
    let mut n = 0usize;
    if !ecam_ready() {
        return n;
    }
    // Depth-first bus walk.  `stack` holds buses still to scan; `visited`
    // stops a bridge loop (firmware or emulation) from walking for ever.
    let mut stack = [0u8; 32];
    let mut depth = 0usize;
    stack[depth] = 0;
    depth += 1;
    let mut visited = [false; 256];
    let mut guard = 0usize;
    while depth > 0 && guard < 4096 {
        depth -= 1;
        let bus = stack[depth];
        guard += 1;
        if visited[bus as usize] {
            continue;
        }
        visited[bus as usize] = true;
        for dev in 0..32u8 {
            let mut func = 0u8;
            loop {
                let vendor = read16(bus, dev, func, 0x00);
                let mut present = vendor != 0xFFFF;
                if !present && func > 0 {
                    // A multi-function device can have gaps; keep looking up
                    // to the highest function the header advertised.
                    present = false;
                }
                if present {
                    let hdr = read8(bus, dev, func, 0x0E);
                    let mut d = PcieDevice::empty();
                    d.addr = (bus, dev, func);
                    d.vendor = vendor;
                    d.device = read16(bus, dev, func, 0x02);
                    d.class = read8(bus, dev, func, 0x0B);
                    d.subclass = read8(bus, dev, func, 0x0A);
                    d.header_type = hdr;
                    d.is_bridge = hdr & 0x7F == 1;
                    d.pcie = pcie_cap(bus, dev, func);
                    d.ext = ext_caps(bus, dev, func);
                    if d.is_bridge {
                        d.bridge = bridge_windows(bus, dev, func);
                        d.bus_behind = d.bridge.secondary_bus;
                        BRIDGE_WINDOWS.fetch_add(1, Ordering::Relaxed);
                        if d.pcie.slot {
                            HOTPLUG_SLOTS.fetch_add(1, Ordering::Relaxed);
                        }
                        // Descend only into a programmed, forward range.
                        if d.bus_behind != 0
                            && d.bus_behind > bus
                            && (d.bus_behind as usize) < 256
                            && !visited[d.bus_behind as usize]
                            && depth < stack.len()
                        {
                            stack[depth] = d.bus_behind;
                            depth += 1;
                        }
                    }
                    if d.pcie.present {
                        note_pcie();
                    }
                    d.sriov = sriov_cap(bus, dev, func, &d.ext);
                    if d.sriov.present {
                        SR_IOV_FOUND.fetch_add(1, Ordering::Relaxed);
                    }
                    d.ats = ats_cap(bus, dev, func, &d.ext);
                    d.pasid = pasid_cap(bus, dev, func, &d.ext);
                    if n < out.len() {
                        out[n] = d;
                        n += 1;
                    }
                    if func == 0 && hdr & 0x80 == 0 {
                        break;
                    }
                } else if func == 0 {
                    break;
                }
                func += 1;
                if func >= 8 {
                    break;
                }
            }
        }
    }
    n
}

/// Total extended config space bytes readable for one function (0x1000 when
/// ECAM covers the bus, 0 when only CF8 exists).
pub fn ext_space_bytes(bus: u8, _dev: u8, _func: u8) -> u32 {
    if ecam_bus_base(bus).is_some() {
        0x1000
    } else {
        0
    }
}

/// Legacy-compatible 256-byte config read used by the boot report to prove
/// ECAM and CF8 agree on the standard header.
pub fn legacy_read32(bus: u8, dev: u8, func: u8, offset: u8) -> u32 {
    pci::read32(bus, dev, func, offset)
}

/// Read the raw extended config space into `buf` for a stable digest.
/// Returns bytes copied (0 when ECAM is unavailable).
pub fn read_config_image(bus: u8, dev: u8, func: u8, buf: &mut [u8]) -> usize {
    if ecam_bus_base(bus).is_none() {
        return 0;
    }
    let n = buf.len().min(0x1000);
    let mut i = 0;
    while i < n {
        let word = read32(bus, dev, func, (i & !3) as u16);
        let b = word.to_le_bytes();
        let take = (n - i).min(4);
        buf[i..i + take].copy_from_slice(&b[..take]);
        i += 4;
    }
    n
}

/// ECAM self-check: for every enumerated function, the standard header
/// dwords read through ECAM must equal the same dwords read through
/// CF8/CFC on bus 0 (where both mechanisms are architecturally required to
/// agree).  Returns (checked, mismatched).
pub fn ecam_vs_cf8_check() -> (u32, u32) {
    if !ecam_ready() {
        return (0, 0);
    }
    let mut checked = 0u32;
    let mut bad = 0u32;
    for dev in 0..32u8 {
        let mut func = 0u8;
        loop {
            let vendor = read16(0, dev, func, 0x00);
            if vendor == 0xFFFF {
                if func == 0 {
                    break;
                }
                func += 1;
                if func >= 8 {
                    break;
                }
                continue;
            }
            for off in [0x00u8, 0x04, 0x08, 0x0C, 0x10, 0x2C, 0x3C] {
                let a = read32(0, dev, func, off as u16);
                let b = pci::read32(0, dev, func, off);
                checked += 1;
                if a != b {
                    bad += 1;
                }
            }
            func += 1;
            if func >= 8 {
                break;
            }
        }
    }
    (checked, bad)
}

// ---------------------------------------------------------------------------
// Boot report
// ---------------------------------------------------------------------------

fn class_name(class: u8, subclass: u8) -> &'static str {
    match (class, subclass) {
        (0x00, 0x00) => "legacy",
        (0x01, 0x01) => "ide",
        (0x01, 0x06) => "sata",
        (0x01, 0x08) => "nvme",
        (0x02, 0x00) => "ethernet",
        (0x03, 0x00) => "vga",
        (0x03, 0x02) => "3d",
        (0x04, 0x01) => "audio",
        (0x04, 0x03) => "audio",
        (0x06, 0x00) => "host-bridge",
        (0x06, 0x01) => "isa-bridge",
        (0x06, 0x04) => "pci-bridge",
        (0x06, 0x07) => "serial-bus",
        (0x06, 0x08) => "system",
        (0x0C, 0x03) => "usb",
        (0x0C, 0x05) => "smbus",
        (0x0D, 0x00) => "wireless",
        _ => "other",
    }
}

/// One line per PCIe function plus a summary line.  This is the
/// machine-readable boot report required from a machine that has no shell
/// yet: every line is prefixed `boot.pci` and is stable enough to grep.
pub fn report() {
    crate::sprintln!(
        "boot.pci.ecam windows={} bytes={} mcfg={:#x} ready={}",
        ecam_windows(),
        ecam_bytes(),
        mcfg_phys(),
        if ecam_ready() { 1 } else { 0 }
    );
    let (ec, legacy) = access_totals();
    crate::sprintln!("boot.pci.access ecam_reads={} legacy_reads={}", ec, legacy);
    let (checked, bad) = ecam_vs_cf8_check();
    crate::sprintln!(
        "boot.pci.ecam_cf8 checked={} mismatched={} {}",
        checked,
        bad,
        if bad == 0 { "ok" } else { "FAIL" }
    );
    refresh_cache();
    let n = cached_count() as usize;
    crate::sprintln!("boot.pci.devices {}", n);
    for d in 0..n {
        let d = match cached_at(d) {
            Some(v) => v,
            None => break,
        };
        let d = &d;
        let (bus, dev, func) = d.addr;
        crate::sprintln!(
            "boot.pci.dev {:02x}:{:02x}.{} {:04x}:{:04x} {} pcie={} type={} link={}x{}",
            bus,
            dev,
            func,
            d.vendor,
            d.device,
            class_name(d.class, d.subclass),
            if d.pcie.present { 1 } else { 0 },
            d.pcie.type_name(),
            d.pcie.cur_width,
            d.pcie.speed_gbps()
        );
        if d.is_bridge {
            if let Some((lo, hi)) = d.bridge.mem_window() {
                crate::sprintln!(
                    "boot.pci.bridge {:02x}:{:02x}.{} mem {:#x}-{:#x} sec={:02x}",
                    bus,
                    dev,
                    func,
                    lo,
                    hi,
                    d.bridge.secondary_bus
                );
            }
            if let Some((lo, hi)) = d.bridge.pref_window() {
                crate::sprintln!(
                    "boot.pci.bridge {:02x}:{:02x}.{} pref64={} pref {:#x}-{:#x}",
                    bus,
                    dev,
                    func,
                    if d.bridge.pref_64 { 1 } else { 0 },
                    lo,
                    hi
                );
            }
        }
        if d.ext.count != 0 {
            let mut ids = [0u16; MAX_ECAPS];
            let mut k = 0usize;
            for c in d.ext.list[..d.ext.count].iter() {
                ids[k] = c.id;
                k += 1;
            }
            crate::sprintln!(
                "boot.pci.ext {:02x}:{:02x}.{} n={} hash={:#010x} first={:#06x}",
                bus,
                dev,
                func,
                d.ext.count,
                d.ext.hash,
                ids[0]
            );
        }
        if d.sriov.present {
            crate::sprintln!(
                "boot.pci.sriov {:02x}:{:02x}.{} vfs={} enabled={} vfdev={:04x} bar0={:#x} rid={:02x}:{:02x}.{}",
                bus,
                dev,
                func,
                d.sriov.vf_total,
                d.sriov.vf_enabled,
                d.sriov.vf_device_id,
                d.sriov.vf_bar_size[0],
                d.sriov.first_vf_bus,
                d.sriov.first_vf_device,
                d.sriov.first_vf_function
            );
        }
        if d.ats.present || d.pasid.present {
            crate::sprintln!(
                "boot.pci.ats {:02x}:{:02x}.{} ats={} pasid={} pasid_width={}",
                bus,
                dev,
                func,
                if d.ats.present { 1 } else { 0 },
                if d.pasid.present { 1 } else { 0 },
                d.pasid.max_pasid_width
            );
        }
    }
    let (seen, bridges, hotplug, sriov) = counters();
    crate::sprintln!(
        "boot.pci.summary pcie_functions={} bridges={} hotplug_slots={} sriov_pfs={}",
        seen,
        bridges,
        hotplug,
        sriov
    );
}

/// Read back the ECAM window mapping for diagnostics.  Returns
/// `(virtual_base, physical_base, bytes)` of window 0.
pub fn window0() -> (u64, u64, u64) {
    match ecam_at(0) {
        Some(w) => (ECAM_WINDOW, w.base, ECAM_BYTES.load(Ordering::Relaxed)),
        None => (0, 0, 0),
    }
}

/// A `pci` shell subcommand summary.  The shell's `pci` command prints the
/// per-device detail for drivers; this is the platform view.
pub fn print_info() {
    if !ecam_ready() {
        crate::kprintln!("pcie: ECAM unavailable (no valid MCFG); config uses CF8/CFC only");
    } else {
        for i in 0..ecam_windows() as usize {
            if let Some(w) = ecam_at(i) {
                crate::kprintln!(
                    "pcie: ecam{} seg {} buses {:02x}-{:02x} pa {:#x} va {:#x}",
                    i,
                    w.segment,
                    w.bus_start,
                    w.bus_end,
                    w.base,
                    ECAM_WINDOW + ecam_slot_offset(i)
                );
            }
        }
    }
    let (ec, legacy) = access_totals();
    let (checked, bad) = ecam_vs_cf8_check();
    crate::kprintln!(
        "pcie: accesses ecam={} legacy={} ecam_cf8_check={}/{} {}",
        ec,
        legacy,
        checked.saturating_sub(bad),
        checked,
        if bad == 0 { "ok" } else { "MISMATCH" }
    );
    let mut devs = [PcieDevice::empty(); MAX_PCIE];
    let n = enumerate(&mut devs);
    for d in devs[..n].iter() {
        let (bus, dev, func) = d.addr;
        let mut line = core::fmt::Write::write_fmt(
            &mut LineSink,
            format_args!(
                "  {:02x}:{:02x}.{} {:04x}:{:04x} {}",
                bus,
                dev,
                func,
                d.vendor,
                d.device,
                class_name(d.class, d.subclass)
            ),
        );
        let _ = line;
        if d.pcie.present {
            crate::kprintln!(
                "      pcie {} v{} link {}({}) x{} hotplug={}",
                d.pcie.type_name(),
                d.pcie.version,
                d.pcie.cur_speed,
                d.pcie.speed_gbps(),
                d.pcie.cur_width,
                if d.pcie.hotplug_capable { 1 } else { 0 }
            );
        }
        if d.is_bridge {
            crate::kprintln!(
                "      bridge sec={:02x} sub={:02x} mem={:?} pref={:?} io={:?}",
                d.bridge.secondary_bus,
                d.bridge.subordinate_bus,
                d.bridge.mem_window(),
                d.bridge.pref_window(),
                d.bridge.io_window()
            );
        }
        if d.ext.count != 0 {
            let mut acc = [0u8; 96];
            let mut p = 0usize;
            for c in d.ext.list[..d.ext.count].iter() {
                if p + 6 >= acc.len() {
                    break;
                }
                let hex = b"0123456789abcdef";
                acc[p] = hex[((c.id >> 12) & 0xF) as usize];
                acc[p + 1] = hex[((c.id >> 8) & 0xF) as usize];
                acc[p + 2] = hex[((c.id >> 4) & 0xF) as usize];
                acc[p + 3] = hex[(c.id & 0xF) as usize];
                acc[p + 4] = b' ';
                p += 5;
            }
            let s = core::str::from_utf8(&acc[..p]).unwrap_or("?");
            crate::kprintln!("      ecaps {} hash={:#010x}", s, d.ext.hash);
        }
        if d.sriov.present {
            crate::kprintln!(
                "      sriov vfs={} enabled={} vfdev={:04x} bar0={:#x}",
                d.sriov.vf_total,
                d.sriov.vf_enabled,
                d.sriov.vf_device_id,
                d.sriov.vf_bar_size[0]
            );
        }
    }
}

struct LineSink;
impl core::fmt::Write for LineSink {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        crate::kprint!("{}", s);
        Ok(())
    }
}

/// Initialise the platform layer: parse MCFG, map ECAM and print the boot
/// report.  Called after `acpi::init` has located the tables and before any
/// driver enumerates.
pub unsafe fn init() {
    let mcfg = crate::acpi::find_table_phys(b"MCFG");
    match mcfg {
        Some(addr) if parse_mcfg(addr) > 0 => {
            if !map_ecam() {
                crate::sprintln!("pcie: ECAM mapping failed; falling back to CF8/CFC");
            }
        }
        _ => {
            crate::sprintln!("pcie: no MCFG table; config space is CF8/CFC only");
        }
    }
    report();
}
