//! IOAPIC discovery, redirection-table programming and legacy ISA routing.
//!
//! Scope (M1): every MADT IOAPIC entry is validated and all of its
//! redirection entries are masked at init.  ISA IRQ1 (keyboard), IRQ4 (COM1,
//! when a UART is present) and IRQ12 (PS/2 mouse) are routed to the BSP LAPIC
//! using the MADT interrupt-source override for GSI/polarity/trigger.  The
//! PIT stays on the 8259 PIC through LINT0/ExtINT so existing timer behaviour
//! is unchanged, and ATA remains PIO-polled (it never enables an IRQ).
//!
//! The IOAPIC MMIO page is addressed through the kernel identity map.  The
//! MADT address is rejected when it is not 4 KiB aligned, lies outside the
//! identity-mapped physical range, or overlaps a MEM_USABLE range (which would
//! mean the firmware pointed us at RAM).
//!
//! Deliberately out of scope: x2APIC destinations (APIC IDs above 255),
//! interrupt remapping, routing to APs, level-triggered PCI link routing and
//! changing the PIT away from ExtINT.

use crate::acpi;
use crate::apic;
use crate::irq::{self, Source, MODE_IOAPIC, MODE_PIC};
use crate::pic;
use crate::pmm;
use crate::sync::IrqSpinLock;
use crate::vmm;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

const MAX_IOAPICS: usize = 8;
const MAX_ROUTES: usize = 8;

const IOREGSEL: u32 = 0x00;
const IOWIN: u32 = 0x10;
const REG_ID: u32 = 0x00;
const REG_VER: u32 = 0x01;
const REDTBL_BASE: u32 = 0x10;
const ENTRY_MASK: u64 = 1 << 16;

#[derive(Clone, Copy)]
struct Ioapic {
    valid: bool,
    addr: u64,
    id: u8,
    gsi_base: u32,
    version: u32,
    entries: u32,
}

impl Ioapic {
    const fn empty() -> Self {
        Ioapic {
            valid: false,
            addr: 0,
            id: 0,
            gsi_base: 0,
            version: 0,
            entries: 0,
        }
    }
}

#[derive(Clone, Copy)]
struct Route {
    irq: u8,
    ioapic: u8,
    gsi: u32,
    vector: u8,
    active_low: bool,
    level: bool,
}

impl Route {
    const fn empty() -> Self {
        Route {
            irq: 0,
            ioapic: 0,
            gsi: 0,
            vector: 0,
            active_low: false,
            level: false,
        }
    }
}

/// Public view for the `irq` shell command.
#[derive(Clone, Copy)]
pub struct IoapicInfo {
    pub id: u8,
    pub base: u64,
    pub gsi_base: u32,
    pub version: u32,
    pub entries: u32,
    pub masked: u32,
}

#[derive(Clone, Copy)]
pub struct RouteInfo {
    pub irq: u8,
    pub gsi: u32,
    pub vector: u8,
    pub active_low: bool,
    pub level: bool,
    pub masked: bool,
}

static IOAPIC_LOCK: IrqSpinLock = IrqSpinLock::new();
static READY: AtomicBool = AtomicBool::new(false);
static VALID_IOAPICS: AtomicU32 = AtomicU32::new(0);
static ROUTE_COUNT: AtomicU32 = AtomicU32::new(0);
/// One bit per route: set while that redirection entry is masked.
static ROUTE_MASKED: AtomicU32 = AtomicU32::new(0);
static mut IOAPICS: [Ioapic; MAX_IOAPICS] = [Ioapic::empty(); MAX_IOAPICS];
static mut ROUTES: [Route; MAX_ROUTES] = [Route::empty(); MAX_ROUTES];

pub fn ready() -> bool {
    READY.load(Ordering::Acquire)
}

fn validate_base(base: u64) -> Result<(), &'static str> {
    if base == 0 {
        return Err("zero MMIO address");
    }
    if base & 0xFFF != 0 {
        return Err("MMIO base is not 4 KiB aligned");
    }
    let end = base.checked_add(0x1000).ok_or("MMIO extent overflow")?;
    if end > vmm::PHYS_MAX {
        return Err("MMIO page outside the identity map");
    }
    if pmm::overlaps_usable(base, end) {
        return Err("MMIO page overlaps usable RAM");
    }
    Ok(())
}

/// Read one IOAPIC register.  The selector and window are a pair, so the lock
/// covers both accesses.
fn reg_read(io: &Ioapic, reg: u32) -> u32 {
    let _g = IOAPIC_LOCK.lock();
    unsafe {
        let base = io.addr as *mut u32;
        core::ptr::write_volatile(base, reg);
        core::ptr::read_volatile(base.add((IOWIN / 4) as usize))
    }
}

fn reg_write(io: &Ioapic, reg: u32, value: u32) {
    let _g = IOAPIC_LOCK.lock();
    unsafe {
        let base = io.addr as *mut u32;
        core::ptr::write_volatile(base, reg);
        core::ptr::write_volatile(base.add((IOWIN / 4) as usize), value);
    }
}

fn write_entry_raw(io: &Ioapic, index: u32, low: u32, high: u32) {
    unsafe {
        let base = io.addr as *mut u32;
        core::ptr::write_volatile(base, REDTBL_BASE + index * 2);
        core::ptr::write_volatile(base.add((IOWIN / 4) as usize), low);
        core::ptr::write_volatile(base, REDTBL_BASE + index * 2 + 1);
        core::ptr::write_volatile(base.add((IOWIN / 4) as usize), high);
    }
}

fn write_entry(io: &Ioapic, index: u32, low: u32, high: u32) {
    let _g = IOAPIC_LOCK.lock();
    write_entry_raw(io, index, low, high);
}

fn read_entry(io: &Ioapic, index: u32) -> u64 {
    let _g = IOAPIC_LOCK.lock();
    unsafe {
        let base = io.addr as *mut u32;
        core::ptr::write_volatile(base, REDTBL_BASE + index * 2);
        let low = core::ptr::read_volatile(base.add((IOWIN / 4) as usize));
        core::ptr::write_volatile(base, REDTBL_BASE + index * 2 + 1);
        let high = core::ptr::read_volatile(base.add((IOWIN / 4) as usize));
        low as u64 | ((high as u64) << 32)
    }
}

fn route_index(irq: u8) -> Option<usize> {
    let n = ROUTE_COUNT.load(Ordering::Relaxed) as usize;
    unsafe {
        for i in 0..n.min(MAX_ROUTES) {
            if ROUTES[i].irq == irq {
                return Some(i);
            }
        }
    }
    None
}

fn find_ioapic(gsi: u32) -> Option<usize> {
    let n = VALID_IOAPICS.load(Ordering::Relaxed) as usize;
    unsafe {
        for i in 0..n.min(MAX_IOAPICS) {
            let io = &IOAPICS[i];
            if io.valid && gsi >= io.gsi_base && gsi < io.gsi_base.saturating_add(io.entries) {
                return Some(i);
            }
        }
    }
    None
}

fn mask_all(io: &Ioapic) {
    let mut i = 0;
    while i < io.entries {
        write_entry(io, i, ENTRY_MASK as u32, 0);
        i += 1;
    }
}

/// Program one redirection entry.  The entry is written masked first, then
/// the destination/vector, then unmasked when `enabled`.
fn program(route: &Route, enabled: bool, bsp_id: u32) {
    let _g = IOAPIC_LOCK.lock();
    unsafe {
        let io = &IOAPICS[route.ioapic as usize];
        let index = route.gsi - io.gsi_base;
        let low = route.vector as u32
            | if route.active_low { 1 << 13 } else { 0 }
            | if route.level { 1 << 15 } else { 0 }
            | if enabled { 0 } else { ENTRY_MASK as u32 };
        let high = (bsp_id & 0xFF) << 24;
        // Mask first so a half-written entry can never fire.
        write_entry_raw(io, index, ENTRY_MASK as u32, high);
        write_entry_raw(io, index, low, high);
    }
}

fn add_route(irq_no: u8) -> bool {
    let (gsi, flags) = match acpi::iso_for_irq(irq_no) {
        Some(v) => v,
        None => (irq_no as u32, 0u16),
    };
    let Some(ioapic) = find_ioapic(gsi) else {
        crate::sprintln!(
            "irq: ISA IRQ{} -> GSI {} has no IOAPIC entry; PIC retained",
            irq_no,
            gsi
        );
        return false;
    };
    let n = ROUTE_COUNT.load(Ordering::Relaxed) as usize;
    if n >= MAX_ROUTES {
        return false;
    }
    let route = Route {
        irq: irq_no,
        ioapic: ioapic as u8,
        gsi,
        vector: irq::LEGACY_VECTOR_BASE + irq_no,
        active_low: flags & 3 == 3,
        level: (flags >> 2) & 3 == 3,
    };
    unsafe {
        ROUTES[n] = route;
    }
    ROUTE_COUNT.store((n + 1) as u32, Ordering::Release);
    // From here on the 8259 line is masked; the IOAPIC entry is the only
    // delivery path.  `apply_irq` decides whether it is unmasked.
    pic::mask(irq_no);
    let masked = !irq::requested(irq_no);
    // Choose the dispatch path *before* the final unmasked redirection write:
    // an IOAPIC vector that becomes deliverable immediately must not be
    // mistaken for a PIC vector (which would EOI the wrong controller and
    // leave the LAPIC in-service bit set).
    irq::set_legacy_source(irq_no, if masked { Source::Pic } else { Source::Ioapic });
    program(&route, !masked, apic::id());
    if masked {
        ROUTE_MASKED.fetch_or(1 << n, Ordering::Release);
    } else {
        ROUTE_MASKED.fetch_and(!(1 << n), Ordering::Release);
    }
    crate::sprintln!(
        "irq: IOAPIC{} irq{} -> gsi{} vec {:#04x} {}{} {}",
        ioapic,
        irq_no,
        gsi,
        route.vector,
        if route.active_low { "active-low" } else { "active-high" },
        if route.level { " level" } else { " edge" },
        if masked { "(masked)" } else { "(PIC masked)" }
    );
    true
}

/// Probe and mask every MADT IOAPIC, then route the fixed ISA set to the BSP.
/// Returns true only when at least one route is live.
pub fn init() -> bool {
    if !crate::cpu::features().apic {
        crate::sprintln!("irq: IOAPIC unavailable (CPU has no local APIC) - PIC retained");
        return false;
    }
    if acpi::ioapic_count() == 0 {
        crate::sprintln!("irq: no IOAPIC in MADT - PIC retained");
        return false;
    }

    // The BSP's LAPIC must be software-enabled before any IOAPIC destination
    // can be delivered.  LINT0 stays ExtINT so the 8259/PIT path survives.
    unsafe {
        apic::force_xapic();
        apic::init_local();
        apic::connect_pic();
    }
    let bsp_id = apic::id();
    if bsp_id > 255 {
        crate::sprintln!(
            "irq: BSP APIC id {} above 255; x2APIC destinations are out of scope - PIC retained",
            bsp_id
        );
        return false;
    }

    let mut valid = 0u32;
    let mut total_entries = 0u32;
    for i in 0..acpi::ioapic_count() as usize {
        let addr = acpi::ioapic_addr_at(i) as u64;
        match validate_base(addr) {
            Ok(()) => {}
            Err(e) => {
                crate::sprintln!("irq: IOAPIC{} at {:#x} rejected: {}", i, addr, e);
                continue;
            }
        }
        let mut io = Ioapic {
            valid: true,
            addr,
            id: acpi::ioapic_id_at(i),
            gsi_base: acpi::ioapic_gsi_base_at(i),
            version: 0,
            entries: 0,
        };
        io.version = reg_read(&io, REG_VER);
        let detected_id = (reg_read(&io, REG_ID) >> 24) as u8;
        if detected_id != 0xFF {
            io.id = detected_id;
        }
        io.entries = ((io.version >> 16) & 0xFF) + 1;
        if io.version == 0xFFFF_FFFF || io.entries == 0 || io.entries > 240 {
            crate::sprintln!(
                "irq: IOAPIC{} at {:#x} did not respond (ver {:#x}); ignored",
                i,
                addr,
                io.version
            );
            continue;
        }
        mask_all(&io);
        unsafe {
            IOAPICS[valid as usize] = io;
        }
        valid += 1;
        total_entries += io.entries;
        crate::sprintln!(
            "irq: IOAPIC{} id {} at {:#x} ver {:#x}, {} entries masked",
            valid - 1,
            io.id,
            io.addr,
            io.version,
            io.entries
        );
    }
    if valid == 0 {
        crate::sprintln!("irq: no usable IOAPIC - PIC retained");
        return false;
    }
    VALID_IOAPICS.store(valid, Ordering::Release);
    let _ = total_entries;

    // ISA routes: keyboard, COM1 (if the UART is present) and PS/2 mouse.
    add_route(1);
    if crate::serial_input::present() {
        add_route(4);
    } else {
        crate::sprintln!("irq: COM1 not present; ISA IRQ4 left on the PIC");
    }
    add_route(12);
    // ATA in this kernel is PIO-polled and never enables IRQ14/15, so there is
    // nothing to route for it.
    READY.store(true, Ordering::Release);
    irq::set_mode(if ROUTE_COUNT.load(Ordering::Relaxed) > 0 {
        MODE_IOAPIC
    } else {
        MODE_PIC
    });
    // Keep the PIC's PIT line requested; routed lines are masked by `add_route`.
    for irq_no in 0..16u8 {
        if route_index(irq_no).is_none() {
            apply_irq(irq_no);
        }
    }
    true
}

/// Apply the requested/actual state of one ISA line, choosing the PIC or the
/// IOAPIC entry according to the current mode.
pub fn apply_irq(irq_no: u8) {
    if irq_no >= 16 {
        return;
    }
    let requested = irq::requested(irq_no);
    let Some(index) = route_index(irq_no) else {
        if requested {
            pic::unmask(irq_no);
        } else {
            pic::mask(irq_no);
        }
        return;
    };
    let live = requested && irq::mode() == MODE_IOAPIC && ready();
    if live {
        // Set the source before the entry can deliver; see add_route.
        irq::set_legacy_source(irq_no, Source::Ioapic);
    }
    unsafe {
        let route = &ROUTES[index];
        program(route, live, apic::id());
    }
    if live {
        ROUTE_MASKED.fetch_and(!(1 << index), Ordering::AcqRel);
        pic::mask(irq_no);
    } else {
        // The entry is masked now, so a later PIC delivery is the only path.
        ROUTE_MASKED.fetch_or(1 << index, Ordering::AcqRel);
        irq::set_legacy_source(irq_no, Source::Pic);
        if requested {
            pic::unmask(irq_no);
        } else {
            pic::mask(irq_no);
        }
    }
}

/// Switch between IOAPIC delivery (`true`) and the legacy PIC (`false`).
/// Returns false when IOAPIC routing was requested but is unavailable.
pub fn set_mode(legacy: bool) -> bool {
    if legacy && !ready() {
        return false;
    }
    irq::set_mode(if legacy { MODE_IOAPIC } else { MODE_PIC });
    let n = ROUTE_COUNT.load(Ordering::Relaxed) as usize;
    unsafe {
        for i in 0..n.min(MAX_ROUTES) {
            apply_irq(ROUTES[i].irq);
        }
    }
    // Non-routed requested lines (notably the PIT on IRQ0) stay as they were.
    for irq_no in 0..16u8 {
        if route_index(irq_no).is_none() {
            apply_irq(irq_no);
        }
    }
    true
}

pub fn route_count() -> u32 {
    ROUTE_COUNT.load(Ordering::Acquire)
}

pub fn route_for_irq(irq_no: u8) -> Option<RouteInfo> {
    let index = route_index(irq_no)?;
    unsafe {
        let r = &ROUTES[index];
        Some(RouteInfo {
            irq: r.irq,
            gsi: r.gsi,
            vector: r.vector,
            active_low: r.active_low,
            level: r.level,
            masked: ROUTE_MASKED.load(Ordering::Acquire) & (1 << index) != 0,
        })
    }
}

pub fn info_at(i: usize) -> Option<IoapicInfo> {
    if i >= VALID_IOAPICS.load(Ordering::Acquire) as usize {
        return None;
    }
    unsafe {
        let io = &IOAPICS[i];
        if !io.valid {
            return None;
        }
        let mut masked = io.entries;
        let n = ROUTE_COUNT.load(Ordering::Relaxed) as usize;
        for r in 0..n.min(MAX_ROUTES) {
            if ROUTES[r].ioapic as usize == i && ROUTE_MASKED.load(Ordering::Acquire) & (1 << r) == 0 {
                masked = masked.saturating_sub(1);
            }
        }
        Some(IoapicInfo {
            id: io.id,
            base: io.addr,
            gsi_base: io.gsi_base,
            version: io.version,
            entries: io.entries,
            masked,
        })
    }
}

pub fn print_info() {
    if !ready() {
        crate::kprintln!("ioapic: none (PIC/PIT retained)");
        return;
    }
    let mut i = 0;
    while let Some(info) = info_at(i) {
        crate::kprintln!(
            "ioapic{}: id={} base={:#x} gsi_base={} ver={:#x} entries={} masked={}",
            i,
            info.id,
            info.base,
            info.gsi_base,
            info.version,
            info.entries,
            info.masked
        );
        i += 1;
    }
    crate::kprintln!(
        "ioapic: mode={} routes={} pic_pit=irq0",
        if irq::mode() == MODE_IOAPIC { "legacy" } else { "poll" },
        route_count()
    );
}

/// Kept for symmetry with the register accessors; the redirection table is
/// not currently dumped.  A future `irq route <n>` can use `read_entry`.
pub fn redirection_entry(irq_no: u8) -> Option<u64> {
    let index = route_index(irq_no)?;
    unsafe {
        let r = &ROUTES[index];
        Some(read_entry(&IOAPICS[r.ioapic as usize], r.gsi - IOAPICS[r.ioapic as usize].gsi_base))
    }
}

// Keep the helper referenced so a future diagnostic can use it without a
// dead_code warning becoming an error if the crate tightens lints.
#[allow(dead_code)]
fn _entry_index(route: &Route) -> u32 {
    unsafe { route.gsi - IOAPICS[route.ioapic as usize].gsi_base }
}
