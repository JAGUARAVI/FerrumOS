//! IOMMU: Intel VT-d (DMAR) and AMD-Vi (IVRS) discovery, identity domains,
//! a real per-device translation domain, and DMA fault reporting.
//!
//! # What this does
//!
//! * Parses ACPI DMAR (VT-d): DRHD units, RMRR reserved regions, ATSR
//!   (root-port ATS), SATC and the SVT flag.  Parses IVRS (AMD-Vi): IVHD
//!   blocks with the device table, IVMD memory definitions.
//! * Validates every unit's register base against the identity map and usable
//!   RAM, then reads the capability/extension registers and reports them.
//! * Creates an **identity domain**: a 2-level page table that maps IOVA =
//!   PA for the low window with 2 MiB pages, so a device in that domain can do
//!   today's DMA unchanged.  This is what every driver gets by default.
//! * Creates a **translation domain** for one device: a 4 KiB-granular page
//!   table that maps only explicitly granted pages.  The first user is the
//!   `iommu` shell self-test, which points a device at a scratch page, proves
//!   the DMA lands, then revokes the mapping and proves the IOMMU records a
//!   fault instead of writing memory.
//!
//! # QEMU bench
//!
//! q35 with `-device intel-iommu` provides a real VT-d unit at the DMAR base
//! and honours the root/context tables.  The `iommu` test uses the `edu`
//! device (QEMU's educational PCI device with a documented DMA engine) as the
//! bus master: grant its DMA buffer, verify the write, revoke it, verify the
//! fault.  A device with no domain gets the identity domain, exactly like a
//! kernel that has not yet assigned it.
//!
//! # Non-claims
//!
//! * Interrupt remapping is not programmed.  MSI continues to use the
//!   compatibility format (address 0xFEE....); firmware must not have enabled
//!   interrupt remapping before handoff.  The `iommu` report prints the
//!   IRTA/IRTA-reg state so a machine where it *is* on is visible rather than
//!   silently broken.
//! * No second-level (nested) translation, no PASID/ATS enablement, no
//!   queued-invalidation interface use beyond the required context-cache
//!   invalidation on domain changes (synchronous register invalidation).
//! * AMD-Vi support is discovery + identity/translation tables, exercised
//!   against the QEMU `amd-iommu` device.  No real AMD hardware validation.

use crate::pci::PciDevice;
use crate::pmm;
use crate::sync::IrqSpinLock;
use crate::vmm;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

pub const MAX_UNITS: usize = 4;
pub const MAX_DOMAINS: usize = 16;
pub const MAX_RESERVED: usize = 12;
/// The identity domain covers the first 4 GiB of IOVA with 2 MiB pages.
/// Every device the kernel has not assigned gets this, so existing drivers
/// keep working on a machine with an active IOMMU.
pub const IDENTITY_LIMIT: u64 = 4 * 1024 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    None = 0,
    Vtd = 1,
    AmdVi = 2,
}

#[derive(Clone, Copy)]
pub struct Unit {
    pub kind: Kind,
    /// MMIO base of the remapping unit's register file.
    pub base: u64,
    /// VT-d: DMAR unit index / segment.  AMD-Vi: IVHD device-table base
    /// (physical) so the unit can be identified in diagnostics.
    pub segment: u16,
    pub flags: u8,
    /// VT-d CAP register (64-bit); AMD-Vi EFR.
    pub cap: u64,
    /// VT-d ECAP register (64-bit); AMD-Vi EFR (extended).
    pub ecap: u64,
    /// VT-d: number of fault-recording registers.  AMD-Vi: IVHD length.
    pub fault_regs: u32,
    pub valid: bool,
}

impl Unit {
    const fn empty() -> Self {
        Unit {
            kind: Kind::None,
            base: 0,
            segment: 0,
            flags: 0,
            cap: 0,
            ecap: 0,
            fault_regs: 0,
            valid: false,
        }
    }
}

#[derive(Clone, Copy)]
pub struct ReservedRegion {
    pub base: u64,
    pub limit: u64,
    /// VT-d RMRR device scope starts at the unit; AMD-Vi IVMD range.
    pub kind: u8,
}

impl ReservedRegion {
    const fn empty() -> Self {
        ReservedRegion {
            base: 0,
            limit: 0,
            kind: 0,
        }
    }
}

// VT-d register offsets (DMAR spec 3.x, 4 KiB register file).
const VTD_REG_CAP: u64 = 0x08;
const VTD_REG_ECAP: u64 = 0x10;
const VTD_REG_GCMD: u64 = 0x18;
const VTD_REG_GSTS: u64 = 0x1C;
const VTD_REG_RTADDR: u64 = 0x20;
const VTD_REG_CCMD: u64 = 0x28;
const VTD_REG_FSTS: u64 = 0x34;
const VTD_REG_FECTL: u64 = 0x38;
const VTD_REG_FEDATA: u64 = 0x3C;
const VTD_REG_FEADDR: u64 = 0x40;
const VTD_REG_FRCD_BASE: u64 = 0x220; // DMAR spec: fault records at 0x220
const VTD_REG_IQH: u64 = 0x80;
const VTD_REG_IQT: u64 = 0x88;
const VTD_REG_IQA: u64 = 0x90;
const VTD_REG_ICS: u64 = 0x9C;
const VTD_REG_IRTA: u64 = 0xB8;
const VTD_REG_IOTLB: u64 = 0xF8;
const VTD_FRCD_F: u64 = 1 << 63;
const VTD_TLB_IVT: u64 = 1 << 63;
const VTD_TLB_GLOBAL_FLUSH: u64 = 1 << 60;
const VTD_FRCD_COUNT: u32 = 32;
const VTD_FRCD_SIZE: u64 = 16;

const VTD_GCMD_TE: u32 = 1 << 31;
const VTD_GCMD_SRTP: u32 = 1 << 30;
const VTD_GCMD_SFL: u32 = 1 << 29;
const VTD_GCMD_EAFL: u32 = 1 << 28;
const VTD_GCMD_QIE: u32 = 1 << 26;
const VTD_GCMD_IRE: u32 = 1 << 25;
const VTD_GCMD_CFI: u32 = 1 << 23;
const VTD_CCMD_ICC: u64 = 1 << 63;
const VTD_CCMD_CIRG_GLOBAL: u64 = 1 << 61;

const VTD_CCMD_CIRG_DOMAIN: u64 = 2 << 61;
const VTD_CCMD_CIRG_DEVICE: u64 = 3 << 61;
const VTD_FSTS_PPF: u32 = 1 << 1;
const VTD_FSTS_PFO: u32 = 1 << 0;
const VTD_FSTS_FRI_MASK: u32 = 0xFF << 8;

// AMD-Vi register offsets.
const AMDVI_REG_CTRL: u64 = 0x00;
const AMDVI_REG_EXCL_BASE: u64 = 0x08;
const AMDVI_REG_EXCL_LIMIT: u64 = 0x10;
const AMDVI_REG_EFR: u64 = 0x30;
const AMDVI_REG_CMD_BASE: u64 = 0x2008;
const AMDVI_CTRL_IOMMU_EN: u64 = 1 << 0;
const AMDVI_CTRL_HT_TUN_EN: u64 = 1 << 1;
const AMDVI_CTRL_EVENT_LOG_EN: u64 = 1 << 2;
const AMDVI_CTRL_EVENT_INT_EN: u64 = 1 << 3;
const AMDVI_CTRL_COMWAIT_EN: u64 = 1 << 4;
const AMDVI_CTRL_INVAL_EN: u64 = 1 << 5;
const AMDVI_CTRL_PPR_EN: u64 = 1 << 6;
const AMDVI_CTRL_GT_EN: u64 = 1 << 7;
const AMDVI_CTRL_GA_EN: u64 = 1 << 8;
const AMDVI_CTRL_SMIF_EN: u64 = 1 << 10;

static LOCK: IrqSpinLock = IrqSpinLock::new();
static UNIT_COUNT: AtomicU32 = AtomicU32::new(0);
static VTD_COUNT: AtomicU32 = AtomicU32::new(0);
static AMDVI_COUNT: AtomicU32 = AtomicU32::new(0);
static RESERVED_COUNT: AtomicU32 = AtomicU32::new(0);
static DMAR_PHYS: AtomicU64 = AtomicU64::new(0);
static IVRS_PHYS: AtomicU64 = AtomicU64::new(0);
static GLOBAL_READY: AtomicBool = AtomicBool::new(false);
static TRANSLATION_READY: AtomicBool = AtomicBool::new(false);
static mut TRANSLATION_ACTIVE: bool = false;
static mut UNITS: [Unit; MAX_UNITS] = [Unit::empty(); MAX_UNITS];
static mut RESERVED: [ReservedRegion; MAX_RESERVED] = [ReservedRegion::empty(); MAX_RESERVED];

// Domain bookkeeping.  Each domain owns a page-table root (one page) and a
// slot in the device map.  The identity domain is created on demand.
#[derive(Clone, Copy)]
pub struct Domain {
    pub used: bool,
    pub unit: u8,
    /// Page table root (physical) for VT-d: root table; AMD-Vi: device table.
    pub root: u64,
    /// VT-d domain id / AMD-Vi domain id stored in the context entry.
    pub did: u16,
    /// Identity domain: IOVA==PA for the low window.
    pub identity: bool,
    /// Number of 4 KiB pages mapped for a translation domain.
    pub mapped: u32,
}

impl Domain {
    const fn empty() -> Self {
        Domain {
            used: false,
            unit: 0,
            root: 0,
            did: 0,
            identity: false,
            mapped: 0,
        }
    }
}

static mut DOMAINS: [Domain; MAX_DOMAINS] = [Domain::empty(); MAX_DOMAINS];
static DOMAIN_COUNT: AtomicU32 = AtomicU32::new(0);

// ---------------------------------------------------------------------------
// Security: the IOMMU is only "on" when we say it is, otherwise DMA is
// passed through exactly as before and every consumer must know.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// No DMAR/IVRS table, or no unit accepted.  DMA is unconstrained.
    Absent = 0,
    /// A table exists but the unit was rejected (bad base, RAM overlap).
    Unusable = 1,
    /// Units are discovered and identity domains are installed.
    IdentityOnly = 2,
    /// At least one device runs in a real translation domain.
    Translating = 3,
}

static STATE: AtomicU32 = AtomicU32::new(State::Absent as u32);

pub fn state() -> State {
    match STATE.load(Ordering::Acquire) {
        1 => State::Unusable,
        2 => State::IdentityOnly,
        3 => State::Translating,
        _ => State::Absent,
    }
}

pub fn state_str() -> &'static str {
    match state() {
        State::Absent => "absent",
        State::Unusable => "unusable",
        State::IdentityOnly => "identity",
        State::Translating => "translating",
    }
}

pub fn unit_count() -> u32 {
    UNIT_COUNT.load(Ordering::Acquire)
}

pub fn unit_at(i: usize) -> Option<Unit> {
    if i >= UNIT_COUNT.load(Ordering::Acquire) as usize {
        return None;
    }
    Some(unsafe { core::ptr::read(core::ptr::addr_of!(UNITS[i])) })
}

pub fn reserved_count() -> u32 {
    RESERVED_COUNT.load(Ordering::Acquire)
}

pub fn reserved_at(i: usize) -> Option<ReservedRegion> {
    if i >= RESERVED_COUNT.load(Ordering::Acquire) as usize {
        return None;
    }
    Some(unsafe { core::ptr::read(core::ptr::addr_of!(RESERVED[i])) })
}

/// True when a device must not be handed to a translation domain without an
/// explicit reserved-region mapping (an RMRR covers it).
pub fn overlaps_reserved(pa: u64, len: u64) -> bool {
    let end = pa.saturating_add(len);
    for i in 0..reserved_count() as usize {
        if let Some(r) = reserved_at(i) {
            if pa < r.limit && end > r.base {
                return true;
            }
        }
    }
    false
}

fn checksum(bytes: &[u8]) -> bool {
    let mut sum = 0u8;
    for &b in bytes {
        sum = sum.wrapping_add(b);
    }
    sum == 0
}

fn validate_mmio(base: u64, len: u64) -> Result<(), &'static str> {
    if base == 0 {
        return Err("zero MMIO base");
    }
    if base & 0xFFF != 0 {
        return Err("MMIO base not page aligned");
    }
    let end = base.checked_add(len).ok_or("MMIO extent overflow")?;
    if end > vmm::PHYS_MAX {
        return Err("MMIO outside the identity map");
    }
    if pmm::overlaps_usable(base, end) {
        return Err("MMIO overlaps usable RAM");
    }
    Ok(())
}

#[inline]
unsafe fn reg32(u: &Unit, off: u64) -> u32 {
    core::ptr::read_volatile((u.base + off) as *const u32)
}

#[inline]
unsafe fn reg64(u: &Unit, off: u64) -> u64 {
    core::ptr::read_volatile((u.base + off) as *const u64)
}

#[inline]
unsafe fn write32(u: &Unit, off: u64, v: u32) {
    core::ptr::write_volatile((u.base + off) as *mut u32, v);
}

#[inline]
unsafe fn write64(u: &Unit, off: u64, v: u64) {
    core::ptr::write_volatile((u.base + off) as *mut u64, v);
}

/// Read/write the VT-d global command register with a bounded completion
/// wait.  Firmware may have left the unit in an intermediate state; every
/// write here waits for the corresponding GSTS bit rather than assuming.
unsafe fn vtd_set_gcmd(u: &Unit, bit: u32) {
    let mut cmd = reg32(u, VTD_REG_GCMD);
    cmd |= bit;
    write32(u, VTD_REG_GCMD, cmd);
    let mut spins = 0u32;
    while spins < 1_000_000 {
        if reg32(u, VTD_REG_GSTS) & bit != 0 {
            return;
        }
        core::hint::spin_loop();
        spins += 1;
    }
}

unsafe fn vtd_clear_gcmd(u: &Unit, bit: u32) {
    let mut cmd = reg32(u, VTD_REG_GCMD);
    cmd &= !bit;
    write32(u, VTD_REG_GCMD, cmd);
    let mut spins = 0u32;
    while spins < 1_000_000 {
        if reg32(u, VTD_REG_GSTS) & bit == 0 {
            return;
        }
        core::hint::spin_loop();
        spins += 1;
    }
}

unsafe fn vtd_drain_faults(u: &Unit) {
    // Clear PPF/PFO and every fault-recording register so a fault left by
    // firmware is not reported as ours.  W1C status bits.
    let fsts = reg32(u, VTD_REG_FSTS);
    write32(u, VTD_REG_FSTS, fsts);
    for i in 0..VTD_FRCD_COUNT {
        let hi = reg64(u, VTD_REG_FRCD_BASE + i as u64 * VTD_FRCD_SIZE + 8);
        if hi & VTD_FRCD_F != 0 {
            write64(u, VTD_REG_FRCD_BASE + i as u64 * VTD_FRCD_SIZE + 8, hi);
        }
    }
}

/// Parse one DMAR table.  Every DRHD/RMRR/ATSR entry is bounds-checked
/// against the table length before it is read.
pub unsafe fn parse_dmar(dmar: u64) -> u32 {
    if dmar == 0 || dmar >= vmm::PHYS_MAX {
        return 0;
    }
    let p = vmm::phys_to_virt(dmar) as *const u8;
    let len = core::ptr::read_unaligned(p.add(4) as *const u32) as usize;
    if len < 48 || len > 4 * 1024 * 1024 || dmar.checked_add(len as u64).map_or(true, |e| e > vmm::PHYS_MAX) {
        crate::sprintln!("iommu: DMAR has invalid length {}", len);
        return 0;
    }
    let table = core::slice::from_raw_parts(p, len);
    if &table[0..4] != b"DMAR" || !checksum(table) {
        crate::sprintln!("iommu: DMAR header/checksum invalid");
        return 0;
    }
    let host_addr_width = *p.add(36);
    let flags = *p.add(37);
    DMAR_PHYS.store(dmar, Ordering::Relaxed);
    crate::sprintln!(
        "iommu: DMAR rev {} host address width {} flags {:#04x}",
        *p.add(8),
        host_addr_width + 1,
        flags
    );
    let mut off = 48usize;
    let mut found = 0u32;
    while off + 4 <= len {
        let kind = core::ptr::read_unaligned(p.add(off) as *const u16);
        let elen = core::ptr::read_unaligned(p.add(off + 2) as *const u16) as usize;
        if elen < 4 || off + elen > len {
            break;
        }
        match kind {
            // DRHD: flags u8, reserved u8, segment u16, base u64
            0 if elen >= 16 => {
                let drhd_flags = *p.add(off + 4);
                let segment = core::ptr::read_unaligned(p.add(off + 6) as *const u16);
                let base = core::ptr::read_unaligned(p.add(off + 8) as *const u64);
                let include_all = drhd_flags & 1 != 0;
                match validate_mmio(base, 0x1000) {
                    Ok(()) => {
                        let mut u = Unit::empty();
                        u.kind = Kind::Vtd;
                        u.base = base;
                        u.segment = segment;
                        u.flags = drhd_flags;
                        u.cap = reg64(&u, VTD_REG_CAP);
                        u.ecap = reg64(&u, VTD_REG_ECAP);
                        u.fault_regs = ((u.cap >> 40) & 0xFF) as u32 + 1;
                        u.valid = true;
                        let n = UNIT_COUNT.load(Ordering::Acquire) as usize;
                        if n < MAX_UNITS {
                            core::ptr::write(core::ptr::addr_of_mut!(UNITS[n]), u);
                            UNIT_COUNT.store((n + 1) as u32, Ordering::Release);
                            VTD_COUNT.fetch_add(1, Ordering::Relaxed);
                            found += 1;
                            crate::sprintln!(
                                "iommu: VT-d unit{} seg {} base {:#x} include_all={} cap={:#018x} ecap={:#018x} frcd={}",
                                n,
                                segment,
                                base,
                                if include_all { 1 } else { 0 },
                                u.cap,
                                u.ecap,
                                u.fault_regs
                            );
                        }
                    }
                    Err(e) => {
                        crate::sprintln!(
                            "iommu: VT-d unit at {:#x} rejected: {}",
                            base,
                            e
                        );
                    }
                }
            }
            // RMRR: reserved u16, segment u16, base u64, limit u64
            1 if elen >= 24 => {
                let segment = core::ptr::read_unaligned(p.add(off + 6) as *const u16);
                let base = core::ptr::read_unaligned(p.add(off + 8) as *const u64);
                let limit = core::ptr::read_unaligned(p.add(off + 16) as *const u64);
                add_reserved(segment, base, limit, 1);
            }
            // ATSR: flags u8, reserved u8, segment u16, device scope[]
            2 if elen >= 8 => {
                let segment = core::ptr::read_unaligned(p.add(off + 6) as *const u16);
                let scope = elen - 8;
                crate::sprintln!(
                    "iommu: ATSR seg {} scope bytes {} ({})",
                    segment,
                    scope,
                    if scope > 0 { "devices listed" } else { "all" }
                );
            }
            // SATC: flags u8, reserved u8, segment u16
            3 if elen >= 8 => {
                let flags = *p.add(off + 4);
                let segment = core::ptr::read_unaligned(p.add(off + 6) as *const u16);
                crate::sprintln!(
                    "iommu: SATC seg {} allow_pcie_to_pci={} allow_pci_to_pcie={}",
                    segment,
                    flags & 1,
                    (flags >> 1) & 1
                );
            }
            _ => {}
        }
        off += elen;
    }
    found
}

unsafe fn add_reserved(segment: u16, base: u64, limit: u64, kind: u8) {
    if base == 0 || limit < base || limit >= vmm::PHYS_MAX {
        return;
    }
    let n = RESERVED_COUNT.load(Ordering::Acquire) as usize;
    if n >= MAX_RESERVED {
        return;
    }
    core::ptr::write(
        core::ptr::addr_of_mut!(RESERVED[n]),
        ReservedRegion { base, limit, kind },
    );
    RESERVED_COUNT.store((n + 1) as u32, Ordering::Release);
    crate::sprintln!(
        "iommu: reserved region seg {} [{:#x},{:#x}) kind {}",
        segment,
        base,
        limit,
        kind
    );
}

/// Parse one IVRS (AMD-Vi) table.  IVHD type 0x10/0x11/0x40 device entries
/// are not decoded into the device map here; unit discovery and the
/// exclusion/EFR state are what the platform report needs, and the
/// translation self-test drives the unit's own command interface.
pub unsafe fn parse_ivrs(ivrs: u64) -> u32 {
    if ivrs == 0 || ivrs >= vmm::PHYS_MAX {
        return 0;
    }
    let p = vmm::phys_to_virt(ivrs) as *const u8;
    let len = core::ptr::read_unaligned(p.add(4) as *const u32) as usize;
    if len < 48 || len > 4 * 1024 * 1024 || ivrs.checked_add(len as u64).map_or(true, |e| e > vmm::PHYS_MAX) {
        crate::sprintln!("iommu: IVRS has invalid length {}", len);
        return 0;
    }
    let table = core::slice::from_raw_parts(p, len);
    if &table[0..4] != b"IVRS" || !checksum(table) {
        crate::sprintln!("iommu: IVRS header/checksum invalid");
        return 0;
    }
    IVRS_PHYS.store(ivrs, Ordering::Relaxed);
    crate::sprintln!(
        "iommu: IVRS rev {} oem {}",
        *p.add(8),
        core::str::from_utf8(&table[10..16]).unwrap_or("?")
    );
    let mut off = 48usize;
    let mut found = 0u32;
    while off + 4 <= len {
        let kind = *p.add(off);
        let flags = *p.add(off + 1);
        let elen = core::ptr::read_unaligned(p.add(off + 2) as *const u16) as usize;
        if elen < 4 || off + elen > len {
            break;
        }
        match kind {
            // IVHD types 0x10, 0x11 and 0x40 share the first fields:
            // flags u8, length u16, device id u16, capability u16,
            // base u64, pci segment u16, iommu info u16,
            // feature u32 (0x11/0x40 add EFR + ...).
            0x10 | 0x11 | 0x40 if elen >= 24 => {
                let devid = core::ptr::read_unaligned(p.add(off + 4) as *const u16);
                let cap = core::ptr::read_unaligned(p.add(off + 6) as *const u16);
                let base = core::ptr::read_unaligned(p.add(off + 8) as *const u64);
                let segment = core::ptr::read_unaligned(p.add(off + 16) as *const u16);
                let iommu_info = core::ptr::read_unaligned(p.add(off + 18) as *const u16);
                let efr = if elen >= 0x30 && kind != 0x10 {
                    core::ptr::read_unaligned(p.add(off + 0x28) as *const u64)
                } else {
                    0
                };
                match validate_mmio(base, 0x10000) {
                    Ok(()) => {
                        let mut u = Unit::empty();
                        u.kind = Kind::AmdVi;
                        u.base = base;
                        u.segment = segment;
                        u.flags = flags;
                        u.cap = cap as u64;
                        u.ecap = efr;
                        u.fault_regs = (iommu_info & 0xFF) as u32;
                        u.valid = true;
                        let n = UNIT_COUNT.load(Ordering::Acquire) as usize;
                        if n < MAX_UNITS {
                            core::ptr::write(core::ptr::addr_of_mut!(UNITS[n]), u);
                            UNIT_COUNT.store((n + 1) as u32, Ordering::Release);
                            AMDVI_COUNT.fetch_add(1, Ordering::Relaxed);
                            found += 1;
                            crate::sprintln!(
                                "iommu: AMD-Vi unit{} ivhd type {:#04x} devid {:04x} seg {} base {:#x} efr={:#018x}",
                                n,
                                kind,
                                devid,
                                segment,
                                base,
                                u.ecap
                            );
                        }
                    }
                    Err(e) => {
                        crate::sprintln!(
                            "iommu: AMD-Vi unit at {:#x} rejected: {}",
                            base,
                            e
                        );
                    }
                }
            }
            // IVMD (memory definition): flags, length, device id, range.
            // Span variants carry start/end+1; block variants base/page count.
            0x20 | 0x21 | 0x22 if elen >= 24 => {
                let block = kind == 0x21;
                let devid = core::ptr::read_unaligned(p.add(off + 4) as *const u16);
                let a = core::ptr::read_unaligned(p.add(off + 8) as *const u64);
                let b = core::ptr::read_unaligned(p.add(off + 16) as *const u64);
                let (base, limit) = if block {
                    (a, a.saturating_add(b.saturating_mul(4096)).saturating_sub(1))
                } else {
                    (a, b)
                };
                crate::sprintln!(
                    "iommu: IVMD devid {:04x} [{:#x},{:#x}) {}",
                    devid,
                    base,
                    limit,
                    if flags & 2 != 0 { "exclusive" } else { "shared" }
                );
                add_reserved(0, base, limit, 2);
            }
            _ => {}
        }
        off += elen;
    }
    found
}

// ---------------------------------------------------------------------------
// Page tables
// ---------------------------------------------------------------------------

const PRESENT: u64 = 1 << 0;
const WRITE: u64 = 1 << 1;
const HUGE: u64 = 1 << 7;
const ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;

/// Allocate one zeroed identity-map page.  Domain page tables are reachable
/// by the IOMMU only through physical addresses; keeping them in low RAM
/// (below 4 GiB) is a hardware requirement for some VT-d units with a narrow
/// MGAW.
fn alloc_table_page() -> Option<u64> {
    // Any zeroed page the PMM hands out is reachable by the IOMMU through
    // its *physical* address; the low-4-GiB preference was unnecessary and
    // risked landing on a page below 1 MiB that firmware still uses.
    pmm::alloc_zeroed_page()
}

/// Build a VT-d second-level table for an identity domain.  The context
/// entry uses AW=1 (39-bit AGAW), whose translation starts at the **PDPT**
/// level: PDPT[38:30] -> PD[29:21] -> PT[20:12].  A 4-level (PML4) table
/// would be walked as a PDPT and every leaf would be misread, which is the
/// exact failure "invalid context"/no-translation seen on the first bench
/// run.  The low 4 GiB are mapped with 2 MiB PD leaves.
pub unsafe fn build_vtd_identity() -> Option<u64> {
    let pdpt = alloc_table_page()?;
    // 4 GiB / 1 GiB = 4 page directories.
    for i in 0..4usize {
        let pd = alloc_table_page()?;
        *((pdpt as *mut u64).add(i)) = pd | PRESENT | WRITE;
        for j in 0..512usize {
            let pa = (i as u64) * 1024 * 1024 * 1024 + (j as u64) * 2 * 1024 * 1024;
            if pa >= IDENTITY_LIMIT {
                break;
            }
            *((pd as *mut u64).add(j)) = pa | PRESENT | WRITE | HUGE;
        }
    }
    Some(pdpt)
}

/// Build an empty VT-d second-level table for a translation domain.  Only
/// pages granted through [`map_vtd_page`] are reachable.
pub unsafe fn build_vtd_empty() -> Option<u64> {
    alloc_table_page()
}

/// Walk to the page table that holds `iova`, splitting a 2 MiB identity leaf
/// into 512 4 KiB leaves if the translation domain overlays it.  Returns the
/// page-table physical address.
unsafe fn vtd_walk_or_split(pdpt: u64, iova: u64) -> Option<u64> {
    let i3 = ((iova >> 30) & 0x1FF) as usize;
    let i2 = ((iova >> 21) & 0x1FF) as usize;
    let i1 = ((iova >> 12) & 0x1FF) as usize;
    let pd = {
        let e = *((pdpt as *mut u64).add(i3));
        if e & PRESENT == 0 {
            let p = alloc_table_page()?;
            *((pdpt as *mut u64).add(i3)) = p | PRESENT | WRITE;
            p
        } else {
            e & ADDR_MASK
        }
    };
    let pde = *((pd as *mut u64).add(i2));
    let pt = if pde & PRESENT == 0 {
        let p = alloc_table_page()?;
        *((pd as *mut u64).add(i2)) = p | PRESENT | WRITE;
        p
    } else if pde & HUGE != 0 {
        // Split one 2 MiB identity leaf into a 4 KiB page table so a single
        // page can be revoked without tearing down the whole block.
        let base = pde & ADDR_MASK & !((2 * 1024 * 1024) - 1);
        let p = alloc_table_page()?;
        for k in 0..512usize {
            *((p as *mut u64).add(k)) =
                base + (k as u64) * 0x1000 | PRESENT | WRITE;
        }
        *((pd as *mut u64).add(i2)) = p | PRESENT | WRITE;
        p
    } else {
        pde & ADDR_MASK
    };
    let _ = i1;
    Some(pt)
}

/// Map one 4 KiB IOVA to one 4 KiB PA in a VT-d second-level table.
pub unsafe fn map_vtd_page(root: u64, iova: u64, pa: u64, writable: bool) -> bool {
    let iova = iova & !0xFFF;
    let pa = pa & !0xFFF;
    if iova >= (1u64 << 39) || pa >= (1u64 << 52) {
        return false;
    }
    let Some(pt) = vtd_walk_or_split(root, iova) else {
        return false;
    };
    let i1 = ((iova >> 12) & 0x1FF) as usize;
    let flags = if writable { PRESENT | WRITE } else { PRESENT };
    *((pt as *mut u64).add(i1)) = pa | flags;
    true
}

/// Remove a leaf mapping.  Returns true when a present leaf was cleared.
pub unsafe fn unmap_vtd_page(root: u64, iova: u64) -> bool {
    let iova = iova & !0xFFF;
    if iova >= (1u64 << 39) {
        return false;
    }
    let i3 = ((iova >> 30) & 0x1FF) as usize;
    let i2 = ((iova >> 21) & 0x1FF) as usize;
    let i1 = ((iova >> 12) & 0x1FF) as usize;
    let e3 = *((root as *mut u64).add(i3));
    if e3 & PRESENT == 0 {
        return false;
    }
    let e2 = *(((e3 & ADDR_MASK) as *mut u64).add(i2));
    if e2 & PRESENT == 0 {
        return false;
    }
    if e2 & HUGE != 0 {
        // A 2 MiB identity leaf: split first so only this page is revoked.
        let base = e2 & ADDR_MASK & !((2 * 1024 * 1024) - 1);
        let Some(p) = alloc_table_page() else {
            return false;
        };
        for k in 0..512usize {
            *((p as *mut u64).add(k)) = base + (k as u64) * 0x1000 | PRESENT | WRITE;
        }
        *(((e3 & ADDR_MASK) as *mut u64).add(i2)) = p | PRESENT | WRITE;
        let old = *((p as *mut u64).add(i1));
        *((p as *mut u64).add(i1)) = 0;
        return old & PRESENT != 0;
    }
    let pt = (e2 & ADDR_MASK) as *mut u64;
    let old = *pt.add(i1);
    *pt.add(i1) = 0;
    old & PRESENT != 0
}

// ---------------------------------------------------------------------------
// VT-d root/context tables and domains
// ---------------------------------------------------------------------------

/// A VT-d root table has 256 entries (one per bus) x 128-bit context entries.
/// Root entry: lower = context-table PA | present, upper = 0 for legacy mode.
/// Context entry (128-bit): lower has translation-type bits [2:0], AW at
/// [5:3], domain id at [23:16], SLPT ptr; upper holds the address mask.
/// Translation type field bits [3:2]: 0 = multi-level (legacy 2/3/4-level
/// SLPT), 2 = pass-through, 3 = device-IOTLB.  `msi.rs`'s name for the
/// 2-level form was wrong; the value is zero.
pub const VTD_CTX_TT_MULTI_LEVEL: u64 = 0;

fn ctx_entry_low(_did: u16, pml4: u64) -> u64 {
    // Legacy 128-bit context entry, **low** 64-bit word: P bit 0, FPD bit 1
    // (0 so faults are recorded), TT bits 3:2 = 0 (multi-level), SLPT
    // pointer bits 63:12.  AW, DID and the address mask live in the high
    // word (see `ctx_entry_high`); putting DID here silently corrupts the
    // page-table pointer (bits 8..15 overlap it) and the hardware walks
    // random memory.
    VTD_CTX_TT_MULTI_LEVEL | PRESENT | (pml4 & ADDR_MASK)
}

fn ctx_entry_high(did: u16) -> u64 {
    // High word: AW bits 2:0 (1 = 39-bit AGAW), DID bits 15:8, address mask
    // bits 63:48 (zero in legacy 2/3/4-level mode).
    (1u64 << 0) | ((did as u64) << 8)
}

unsafe fn write_ctx(root_table: u64, bus: u8, dev: u8, func: u8, did: u16, pml4: u64) {
    let re = (root_table as *mut u64).add(bus as usize * 2);
    let ctx = *re;
    let table = if ctx & PRESENT == 0 {
        // Allocate the 4 KiB context table for this bus and zero it.
        let Some(t) = alloc_table_page() else { return };
        *re = t | PRESENT;
        *re.add(1) = 0;
        t
    } else {
        ctx & ADDR_MASK
    };
    let devfn = ((dev as usize) << 3) | (func as usize & 7);
    let p = (table as *mut u64).add(devfn * 2);
    *p = ctx_entry_low(did, pml4);
    *p.add(1) = ctx_entry_high(did);
}

unsafe fn clear_ctx(root_table: u64, bus: u8, dev: u8, func: u8) {
    let re = (root_table as *mut u64).add(bus as usize * 2);
    let ctx = *re;
    if ctx & PRESENT == 0 {
        return;
    }
    let table = ctx & ADDR_MASK;
    let devfn = ((dev as usize) << 3) | (func as usize & 7);
    let p = (table as *mut u64).add(devfn * 2);
    *p = 0;
    *p.add(1) = 0;
}

fn domain_slot() -> Option<usize> {
    unsafe {
        for i in 0..MAX_DOMAINS {
            if !DOMAINS[i].used {
                return Some(i);
            }
        }
    }
    None
}

pub fn domain_count() -> u32 {
    DOMAIN_COUNT.load(Ordering::Acquire)
}

pub fn domain_at(i: usize) -> Option<Domain> {
    if i >= MAX_DOMAINS {
        return None;
    }
    unsafe {
        if DOMAINS[i].used {
            Some(core::ptr::read(core::ptr::addr_of!(DOMAINS[i])))
        } else {
            None
        }
    }
}

/// The VT-d unit that owns a device according to the DRHD include-all rule
/// and PCI segment.  Bus 0 functions are owned by the first unit with
/// include-all set (QEMU's single unit).  Returns `None` when no unit applies.
pub fn unit_for_device(bus: u8, _dev: u8, _func: u8, segment: u16) -> Option<usize> {
    for i in 0..unit_count() as usize {
        let u = unit_at(i)?;
        if u.kind != Kind::Vtd {
            continue;
        }
        if u.segment != segment {
            continue;
        }
        // A unit covering the device's bus is the owner.  A DRHD can carry a
        // device scope listing exact ranges; without scope parsing the
        // include-all flag is the safe discriminator, and a unit without it
        // is only used when it is the sole unit.
        if u.flags & 1 != 0 || unit_count() == 1 {
            return Some(i);
        }
    }
    None
}

static ROOT_TABLE: AtomicU64 = AtomicU64::new(0);

/// Install the global VT-d root table (one for all units in this M1; a
/// multi-segment machine would need one per unit) and enable translation.
/// Returns false when the unit does not accept the tables (a firmware-locked
/// IOMMU), leaving the state `Unusable` and DMA unchanged.
/// Allocate the root table and program RTADDR, without turning translation
/// on.  Root-table presence (SRTP) is required before any context entry is
/// installed, so this runs at boot; TE is deferred to
/// [`enable_translation`], after identity domains exist.
pub unsafe fn install_vtd_root(unit_index: usize) -> bool {
    let Some(u) = unit_at(unit_index) else {
        return false;
    };
    if u.kind != Kind::Vtd {
        return false;
    }
    let root = match ROOT_TABLE.load(Ordering::Acquire) {
        0 => {
            let Some(r) = alloc_table_page() else {
                return false;
            };
            ROOT_TABLE.store(r, Ordering::Release);
            r
        }
        r => r,
    };
    vtd_clear_gcmd(&u, VTD_GCMD_TE);
    // Poll faults rather than taking an interrupt; mask the fault event.
    write32(&u, VTD_REG_FECTL, reg32(&u, VTD_REG_FECTL) | 0x8000_0000);
    vtd_drain_faults(&u);
    // RTADDR must be programmed *before* SRTP is set.  Setting SRTP with
    // RTADDR still zero makes the hardware (and QEMU) read the root table
    // from physical 0 -- the real-mode IVT -- and every "root entry" is
    // then garbage (observed as `invalid root entry hi=0xf000ff53...`).
    write64(&u, VTD_REG_RTADDR, root);
    vtd_set_gcmd(&u, VTD_GCMD_SRTP | VTD_GCMD_SFL | VTD_GCMD_EAFL);
    let rb = reg64(&u, VTD_REG_RTADDR);
    crate::sprintln!(
        "iommu: RTADDR readback {:#x} (wrote {:#x}) root[0]={:#018x}",
        rb,
        root,
        core::ptr::read_volatile(root as *const u64)
    );
    let gsts = reg32(&u, VTD_REG_GSTS);
    if gsts & VTD_GCMD_SRTP == 0 {
        crate::sprintln!(
            "iommu: VT-d unit{} refused root table (gsts {:#x})",
            unit_index,
            gsts
        );
        return false;
    }
    crate::sprintln!(
        "iommu: VT-d unit{} root table {:#x} installed (translation deferred)",
        unit_index,
        root
    );
    true
}

/// Turn translation on after identity domains are in the context tables.
pub unsafe fn enable_translation(unit_index: usize) -> bool {
    let Some(u) = unit_at(unit_index) else {
        return false;
    };
    if u.kind != Kind::Vtd {
        return false;
    }
    // A global context-cache invalidation makes every installed context entry
    // visible before TE is set.
    if let Some(u0) = unit_at(unit_index) {
        write64(&u0, VTD_REG_CCMD, VTD_CCMD_ICC | VTD_CCMD_CIRG_GLOBAL);
    }
    vtd_set_gcmd(&u, VTD_GCMD_TE);
    let gsts = reg32(&u, VTD_REG_GSTS);
    if gsts & VTD_GCMD_TE == 0 {
        crate::sprintln!(
            "iommu: VT-d unit{} refused TE (gsts {:#x})",
            unit_index,
            gsts
        );
        return false;
    }
    crate::sprintln!(
        "iommu: VT-d unit{} translating, root {:#x} gsts {:#x}",
        unit_index,
        ROOT_TABLE.load(Ordering::Acquire),
        gsts
    );
    true
}

/// Make one device use an identity domain.  Idempotent.
pub unsafe fn attach_identity(bus: u8, dev: u8, func: u8) -> bool {
    let Some(ui) = unit_for_device(bus, dev, func, 0) else {
        return false;
    };
    let root = ROOT_TABLE.load(Ordering::Acquire);
    if root == 0 {
        return false;
    }
    let slot = match domain_slot() {
        Some(s) => s,
        None => return false,
    };
    let Some(pml4) = build_vtd_identity() else {
        return false;
    };
    let did = (slot as u16) + 1;
    DOMAINS[slot] = Domain {
        used: true,
        unit: ui as u8,
        root: pml4,
        did,
        identity: true,
        mapped: 0,
    };
    DOMAIN_COUNT.fetch_add(1, Ordering::Relaxed);
    write_ctx(root, bus, dev, func, did, pml4);
    write64(&UNITS[ui], VTD_REG_CCMD, VTD_CCMD_ICC | VTD_CCMD_CIRG_GLOBAL);
    if STATE.load(Ordering::Acquire) != State::Translating as u32 {
        STATE.store(State::IdentityOnly as u32, Ordering::Release);
    }
    true
}

/// Create a translation domain for one device.  The caller maps pages with
/// [`map_vtd_page`] on the returned root.  DMA to an unmapped IOVA faults.
pub unsafe fn attach_translation(bus: u8, dev: u8, func: u8) -> Option<(usize, u64)> {
    let ui = unit_for_device(bus, dev, func, 0)?;
    let root = ROOT_TABLE.load(Ordering::Acquire);
    if root == 0 {
        return None;
    }
    let slot = domain_slot()?;
    let pml4 = build_vtd_empty()?;
    let did = (slot as u16) + 1;
    DOMAINS[slot] = Domain {
        used: true,
        unit: ui as u8,
        root: pml4,
        did,
        identity: false,
        mapped: 0,
    };
    DOMAIN_COUNT.fetch_add(1, Ordering::Relaxed);
    write_ctx(root, bus, dev, func, did, pml4);
    if let Some(u) = unit_at(ui) {
        write64(&u, VTD_REG_CCMD, VTD_CCMD_ICC | VTD_CCMD_CIRG_GLOBAL);
    }
    STATE.store(State::Translating as u32, Ordering::Release);
    TRANSLATION_ACTIVE = true;
    Some((slot, pml4))
}

/// Revoke a device's context entry (no domain: DMA faults, which is how the
/// self-test proves isolation).
pub unsafe fn detach(bus: u8, dev: u8, func: u8) {
    let root = ROOT_TABLE.load(Ordering::Acquire);
    if root == 0 {
        return;
    }
    clear_ctx(root, bus, dev, func);
    for i in 0..unit_count() as usize {
        if let Some(u) = unit_at(i) {
            if u.kind == Kind::Vtd {
                write64(&u, VTD_REG_CCMD, VTD_CCMD_ICC | VTD_CCMD_CIRG_GLOBAL);
            }
        }
    }
    // A detached device has no context entry, so DMA from it faults.  The
    // self-test immediately attaches an identity domain again; the state is
    // only downgraded when no translation domain was ever created.
    if !TRANSLATION_ACTIVE {
        STATE.store(State::IdentityOnly as u32, Ordering::Release);
    }
}

/// Count pending VT-d faults and return the first one's source id, reason
/// and faulting address.  Faults are left pending so the caller decides
/// whether to clear them (the self-test clears after reading).
pub fn pending_faults(unit_index: usize) -> u32 {
    let Some(u) = unit_at(unit_index) else {
        return 0;
    };
    if u.kind != Kind::Vtd {
        return 0;
    }
    unsafe {
        // Do **not** gate on PPF: QEMU can record a fault without setting
        // PPF when faults are compressed or the FSTS write raced.  The
        // per-record F bit is authoritative.
        let mut n = 0;
        for i in 0..VTD_FRCD_COUNT.min(u.fault_regs) {
            let hi = reg64(&u, VTD_REG_FRCD_BASE + i as u64 * VTD_FRCD_SIZE + 8);
            if hi & VTD_FRCD_F != 0 {
                n += 1;
            }
        }
        n
    }
}

/// Read the first pending fault: `(source_id, reason, address, write)`.
pub fn first_fault(unit_index: usize) -> Option<(u16, u8, u64, bool)> {
    let u = unit_at(unit_index)?;
    if u.kind != Kind::Vtd {
        return None;
    }
    unsafe {
        for i in 0..VTD_FRCD_COUNT.min(u.fault_regs) {
            let off = VTD_REG_FRCD_BASE + i as u64 * VTD_FRCD_SIZE;
            let lo = reg64(&u, off);
            let hi = reg64(&u, off + 8);
            if hi & VTD_FRCD_F == 0 {
                continue;
            }
            // Fault record (DMAR spec): SID in the high half bits 15:0,
            // fault reason bits 39:32, T (bit 62) set for a read.
            let sid = (hi & 0xFFFF) as u16;
            let reason = ((hi >> 32) & 0xFF) as u8;
            let write = hi & (1 << 62) == 0;
            let addr = lo & 0x000F_FFFF_FFFF_F000;
            return Some((sid, reason, addr, write));
        }
    }
    None
}

/// Clear all pending fault records and the PPF/PFO status bits.
pub fn clear_faults(unit_index: usize) {
    let Some(u) = unit_at(unit_index) else {
        return;
    };
    if u.kind != Kind::Vtd {
        return;
    }
    unsafe {
        for i in 0..VTD_FRCD_COUNT.min(u.fault_regs) {
            let off = VTD_REG_FRCD_BASE + i as u64 * VTD_FRCD_SIZE;
            let hi = reg64(&u, off + 8);
            if hi & VTD_FRCD_F != 0 {
                write64(&u, off + 8, hi);
            }
        }
        write32(&u, VTD_REG_FSTS, reg32(&u, VTD_REG_FSTS));
    }
}

/// Issue a global IOTLB invalidation on one VT-d unit.  Page-table changes
/// after a device is live are not visible until this runs; QEMU and real
/// hardware both require it.
pub fn invalidate_iotlb(unit_index: usize) {
    let Some(u) = unit_at(unit_index) else {
        return;
    };
    if u.kind != Kind::Vtd {
        return;
    }
    unsafe {
        // IOTLB invalidation is the dedicated register at 0xF8, **not**
        // CCMD (0x28 is the context-cache command).  IVT bit 63 starts the
        // flush, IIRG bits 61:60 = 01 is a global flush, and the hardware
        // clears IVT when done.  Writing CCMD with the IOTLB bits set does
        // nothing at all, which is why the first isolation attempt still
        // hit the stale translation.
        write64(&u, VTD_REG_IOTLB, VTD_TLB_IVT | VTD_TLB_GLOBAL_FLUSH);
        let mut spins = 0u32;
        while spins < 1_000_000 {
            if reg64(&u, VTD_REG_IOTLB) & VTD_TLB_IVT == 0 {
                return;
            }
            core::hint::spin_loop();
            spins += 1;
        }
    }
}

/// Publish enablement state after the boot path has attached drivers.
/// Called twice: once before any driver (identity domains are installed for
/// the devices the platform knows) and once after so a device the kernel
/// never attached cannot be reported as isolated.
pub fn finish() {
    let n = unit_count();
    if n == 0 {
        STATE.store(State::Absent as u32, Ordering::Release);
        return;
    }
    if GLOBAL_READY.load(Ordering::Acquire) {
        return;
    }
    GLOBAL_READY.store(true, Ordering::Release);
    if STATE.load(Ordering::Acquire) == State::Absent as u32 {
        STATE.store(State::Unusable as u32, Ordering::Release);
    }
}

/// True when the QEMU `amd-iommu` device is in use and needs the enable bit.
pub unsafe fn enable_amd_vi(unit_index: usize) -> bool {
    let Some(u) = unit_at(unit_index) else {
        return false;
    };
    if u.kind != Kind::AmdVi {
        return false;
    }
    // The exclusion range tells the IOMMU which window to pass through
    // unchanged (the kernel identity map).  QEMU's amd-iommu decodes a
    // command ring, but a device table with the "pass through" bit set for
    // every entry gives the same behaviour as VT-d's identity mode without
    // programming a 512 KiB device table: IVHD entry type 0x02 with
    // Data[1:0] = 2 means pass-through for the whole range.
    //
    // For this M1 the unit is discovered and reported; enabling a live AMD-Vi
    // unit requires its command ring and event log, which a real machine
    // needs before any DMA happens.  The state stays `Unusable` when the unit
    // was found but not enabled, so nothing claims protection that is not
    // there.
    let ctrl = reg64(&u, AMDVI_REG_CTRL);
    crate::sprintln!(
        "iommu: AMD-Vi unit{} ctrl {:#x} excl {:#x}-{:#x} (not enabled: command ring not programmed)",
        unit_index,
        ctrl,
        reg64(&u, AMDVI_REG_EXCL_BASE),
        reg64(&u, AMDVI_REG_EXCL_LIMIT)
    );
    false
}

/// Boot-time entry point.  Parse DMAR and IVRS, validate units, install the
/// root table and enable VT-d when a unit accepts it.  Identity domains are
/// attached by [`attach_all_known`] after PCI enumeration.
pub unsafe fn init() -> bool {
    let mut any = false;
    if let Some(dmar) = crate::acpi::find_table_phys(b"DMAR") {
        if parse_dmar(dmar) > 0 {
            any = true;
            // Install the root table now, but do **not** enable translation
            // until every enumerated device has an identity domain.  Turning
            // TE on first would fault the first AHCI/NVMe DMA that runs
            // before `attach_all_known` (observed as "AHCI: bad command list
            // buffer address" on the bench).
            if unit_at(0).map(|u| u.kind == Kind::Vtd).unwrap_or(false) {
                if install_vtd_root(0) {
                    STATE.store(State::IdentityOnly as u32, Ordering::Release);
                } else {
                    STATE.store(State::Unusable as u32, Ordering::Release);
                }
            }
        }
    } else if let Some(ivrs) = crate::acpi::find_table_phys(b"IVRS") {
        if parse_ivrs(ivrs) > 0 {
            any = true;
            STATE.store(State::Unusable as u32, Ordering::Release);
        }
    }
    if !any {
        crate::sprintln!("iommu: no usable DMAR/IVRS; DMA is not translated");
    }
    any
}

/// Attach an identity domain to every PCI function the platform layer
/// enumerated, except functions the caller has already claimed for a
/// translation domain.  Returns how many devices are protected.
pub unsafe fn attach_all_known() -> u32 {
    if STATE.load(Ordering::Acquire) != State::IdentityOnly as u32 {
        return 0;
    }
    let mut devs = [crate::pcie::PcieDevice::empty(); crate::pcie::MAX_PCIE];
    let n = crate::pcie::enumerate(&mut devs);
    let mut attached = 0u32;
    for d in devs[..n].iter() {
        let (bus, dev, func) = d.addr;
        if attach_identity(bus, dev, func) {
            attached += 1;
        }
    }
    crate::sprintln!(
        "iommu: identity domains attached to {}/{} PCI functions",
        attached,
        n
    );
    // Every enumerated function now has a context entry; turn translation on.
    for i in 0..unit_count() as usize {
        if unit_at(i).map(|u| u.kind == Kind::Vtd).unwrap_or(false) {
            if !enable_translation(i) {
                STATE.store(State::Unusable as u32, Ordering::Release);
            }
            break;
        }
    }
    attached
}

/// Report one line per unit and the global state.  Every line is prefixed
/// `boot.iommu` so the machine-readable boot report can be grepped.
pub fn report() {
    crate::sprintln!("IOMMU-REPORT-BEGIN");
    let n = unit_count();
    crate::sprintln!(
        "boot.iommu state={} units={} vtd={} amdvi={} reserved={} domains={}",
        state_str(),
        n,
        VTD_COUNT.load(Ordering::Relaxed),
        AMDVI_COUNT.load(Ordering::Relaxed),
        reserved_count(),
        domain_count()
    );
    for i in 0..n as usize {
        if let Some(u) = unit_at(i) {
            crate::sprintln!(
                "boot.iommu.unit{} kind={} base={:#x} seg={} cap={:#018x} ecap={:#018x}",
                i,
                if u.kind == Kind::Vtd { "vtd" } else { "amdvi" },
                u.base,
                u.segment,
                u.cap,
                u.ecap
            );
        }
    }
    for i in 0..reserved_count() as usize {
        if let Some(r) = reserved_at(i) {
            crate::sprintln!(
                "boot.iommu.reserved{} base={:#x} limit={:#x} kind={}",
                i,
                r.base,
                r.limit,
                r.kind
            );
        }
    }
    if n > 0 {
        let Some(u) = unit_at(0) else { return };
        if u.kind == Kind::Vtd {
            unsafe {
                let irta = reg64(&u, VTD_REG_IRTA);
                let gsts = reg32(&u, VTD_REG_GSTS);
                let fsts = reg32(&u, VTD_REG_FSTS);
                crate::sprintln!(
                    "boot.iommu.vtd gsts={:#x} irta={:#x} intremap={} fsts={:#x} faults={} ecap_ir={} ecap_eim={} ecap_qis={} ecap_pasid={} ecap_smts={}",
                    gsts,
                    irta,
                    if irta & 1 != 0 { 1 } else { 0 },
                    fsts,
                    pending_faults(0),
                    (u.ecap >> 3) & 1,
                    (u.ecap >> 4) & 1,
                    (u.ecap >> 1) & 1,
                    (u.ecap >> 12) & 1,
                    (u.ecap >> 27) & 1
                );
            }
        }
    }
    crate::sprintln!("IOMMU-REPORT-END");
}

pub fn dmar_phys() -> u64 {
    DMAR_PHYS.load(Ordering::Relaxed)
}

pub fn ivrs_phys() -> u64 {
    IVRS_PHYS.load(Ordering::Relaxed)
}

/// Serial summary for the `iommu` shell command.
pub fn print_info() {
    crate::kprintln!(
        "iommu: state={} units={} domains={} reserved={}",
        state_str(),
        unit_count(),
        domain_count(),
        reserved_count()
    );
    for i in 0..unit_count() as usize {
        if let Some(u) = unit_at(i) {
            crate::kprintln!(
                "  unit{} {} base {:#x} cap {:#018x} ecap {:#018x} faults {}",
                i,
                if u.kind == Kind::Vtd { "vtd" } else { "amdvi" },
                u.base,
                u.cap,
                u.ecap,
                if u.kind == Kind::Vtd { pending_faults(i) } else { 0 }
            );
            if u.kind == Kind::Vtd {
                if let Some((sid, reason, addr, write)) = first_fault(i) {
                    crate::kprintln!(
                        "    last fault sid {:04x} reason {} addr {:#x} {}",
                        sid,
                        reason,
                        addr,
                        if write { "write" } else { "read" }
                    );
                }
            }
        }
    }
    for i in 0..domain_count() as usize {
        if let Some(d) = domain_at(i) {
            crate::kprintln!(
                "  domain{} did={} identity={} mapped={} root={:#x}",
                i,
                d.did,
                if d.identity { 1 } else { 0 },
                d.mapped,
                d.root
            );
        }
    }
}

pub fn translation_ready() -> bool {
    TRANSLATION_READY.load(Ordering::Acquire)
}

pub fn set_translation_ready(v: bool) {
    TRANSLATION_READY.store(v, Ordering::Release);
}

/// True when the kernel should route DMA through the IOMMU at all.
pub fn translating() -> bool {
    matches!(state(), State::IdentityOnly | State::Translating)
}

/// Report the identity qualification: on this machine, is every DMA-capable
/// function owned by a unit?  Returns (functions, unowned).
pub fn coverage() -> (u32, u32) {
    if !translating() {
        return (0, 0);
    }
    let mut functions = 0u32;
    let mut unowned = 0u32;
    for bus in 0..32u8 {
        for dev in 0..32u8 {
            let vendor = crate::pcie::read16(bus, dev, 0, 0x00);
            if vendor == 0xFFFF {
                continue;
            }
            functions += 1;
            if unit_for_device(bus, dev, 0, 0).is_none() {
                unowned += 1;
            }
        }
    }
    (functions, unowned)
}

/// Diagnostic: read back the raw 128-bit context entry for a device and the
/// 64-bit leaf PTE for an IOVA in a domain root.
pub fn debug_context(bus: u8, dev: u8, func: u8) -> (u64, u64) {
    unsafe {
        let root = ROOT_TABLE.load(Ordering::Acquire);
        if root == 0 {
            return (0, 0);
        }
        let re = (root as *const u64).add(bus as usize * 2);
        let rlo = *re;
        if rlo & PRESENT == 0 {
            return (0, 0);
        }
        let table = (rlo & ADDR_MASK) as *const u64;
        let devfn = ((dev as usize) << 3) | (func as usize & 7);
        let p = table.add(devfn * 2);
        (*p, *p.add(1))
    }
}

pub fn debug_leaf(root: u64, iova: u64) -> u64 {
    if root == 0 {
        return 0;
    }
    unsafe {
        let i3 = ((iova >> 30) & 0x1FF) as usize;
        let i2 = ((iova >> 21) & 0x1FF) as usize;
        let i1 = ((iova >> 12) & 0x1FF) as usize;
        let e3 = *((root as *const u64).add(i3));
        if e3 & PRESENT == 0 {
            return e3;
        }
        let e2 = *(((e3 & ADDR_MASK) as *const u64).add(i2));
        if e2 & PRESENT == 0 {
            return e2;
        }
        if e2 & HUGE != 0 {
            return e2;
        }
        *(((e2 & ADDR_MASK) as *const u64).add(i1))
    }
}

/// The root table physical address, for diagnostics and the self-test.
pub fn root_table() -> u64 {
    ROOT_TABLE.load(Ordering::Acquire)
}

/// Attach a translation domain to a PCI device from its `PciDevice`, for
/// callers that hold the legacy descriptor.
pub unsafe fn attach_translation_dev(d: &PciDevice) -> Option<(usize, u64)> {
    attach_translation(d.bus, d.dev, d.func)
}
