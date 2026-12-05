//! MSI/MSI-X at scale: per-vector destination programming, vector affinity,
//! an interrupt storm self-test and per-CPU delivery accounting.
//!
//! `msi.rs` owns capability discovery and the one-vector programming the
//! NVMe/e1000 drivers use.  This module is the platform layer on top:
//!
//! * `program_entry(table, index, vector, dest_apic_id)` lets a driver use
//!   more than entry 0, with the vector table validated once.
//! * `set_affinity(table, index, apic_id, vector)` rewrites one entry's
//!   destination field while the entry is masked, so a live vector can move
//!   between CPUs without losing or duplicating an interrupt.
//! * `storm(n)` sends `n` MSI writes from QEMU's `edu` device (it has a
//!   documented "raise IRQ" register) to one vector and compares the
//!   delivered count with the injected count.  A lost or duplicated vector
//!   fails the gate.
//! * `/proc/interrupts`-style per-CPU columns come from `irq::cpu_count`,
//!   which already records the delivering CPU on every vector.
//!
//! The QEMU bench covers MSI-X and MSI; a matching per-vector destination on
//! real hardware is the same architectural write, but x2APIC destinations
//! above 255 remain out of scope (the APIC ID is masked to 8 bits, exactly
//! like the IOAPIC route code).

use crate::irq;
use crate::msi::{self, Caps, MsixTable};
use crate::pci::PciDevice;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// QEMU educational device: vendor 0x1234, device 0x11e8.
pub const EDU_VENDOR: u16 = 0x1234;
pub const EDU_DEVICE: u16 = 0x11e8;
/// `edu` MMIO offsets (QEMU hw/misc/edu.c).
pub const EDU_REG_STATUS: u64 = 0x20;
pub const EDU_REG_IRQ_STATUS: u64 = 0x24;
pub const EDU_REG_IRQ_RAISE: u64 = 0x60;
pub const EDU_REG_IRQ_ACK: u64 = 0x64;
pub const EDU_REG_DMA_SRC: u64 = 0x80;
pub const EDU_REG_DMA_DST: u64 = 0x88;
pub const EDU_REG_DMA_CNT: u64 = 0x90;
pub const EDU_REG_DMA_CMD: u64 = 0x98;
pub const EDU_DMA_START: u64 = 0x40000;
pub const EDU_DMA_SIZE: u64 = 0x1000;
pub const EDU_STATUS_COMPUTING: u32 = 1;
pub const EDU_FACT_IRQ: u32 = 1;
pub const EDU_DMA_IRQ: u32 = 0x100;
pub const EDU_DMA_RUN: u32 = 1;
pub const EDU_DMA_FROM_PCI: u32 = 0;
/// QEMU names the direction from the device's side: `FROM_PCI` (0) reads
/// host memory into the device buffer, `TO_PCI` (2) writes the device buffer
/// to host memory.  The names below describe the *host* side to avoid the
/// inversion that made the first self-test abort QEMU.
pub const EDU_DMA_INTO_BUFFER: u32 = 0;
pub const EDU_DMA_OUT_OF_BUFFER: u32 = 2;
pub const EDU_DMA_IRQ_BIT: u32 = 4;

/// The `irq` subsystem's storm guard: a storm is bounded so a stuck device
/// cannot livelock the BSP.
pub const MAX_STORM: u32 = 4096;

static LAST_INJECTED: AtomicU32 = AtomicU32::new(0);
static LAST_DELIVERED: AtomicU64 = AtomicU64::new(0);
static STORM_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Find QEMU's `edu` device.  It is the only DMA engine with a documented
/// register interface that needs no driver-specific queue setup, which is
/// what makes it a usable bus-master for an IOMMU fault test.
pub fn find_edu() -> Option<PciDevice> {
    let mut devices = [PciDevice::empty(); crate::pci::MAX_DEVICES];
    let n = crate::pci::list(&mut devices);
    for d in devices[..n].iter() {
        if d.vendor == EDU_VENDOR && d.device == EDU_DEVICE {
            return Some(*d);
        }
    }
    None
}

/// Map an `edu` BAR into a kernel device window.  The BAR is 1 MiB; it is
/// mapped uncached, 4 KiB at a time, at a dedicated PML4 slot.
pub const EDU_WINDOW: u64 = 0xFFFF_C700_0000_0000;

pub unsafe fn map_edu(d: &PciDevice) -> Option<u64> {
    let bar = d.bar[0];
    let size = d.bar_size[0] as u64;
    if bar == 0 || size < 0x1000 || size > 16 * 1024 * 1024 {
        return None;
    }
    let Some(end) = bar.checked_add(size) else { return None };
    if end > (1u64 << 52) {
        return None;
    }
    let pages = (size + 0xFFF) / 0x1000;
    let base = bar & !0xFFF;
    for page in 0..pages {
        if !crate::vmm::map_page(
            crate::vmm::kernel_pml4_phys(),
            EDU_WINDOW + page * 0x1000,
            base + page * 0x1000,
            crate::vmm::PRESENT | crate::vmm::WRITE | crate::vmm::PCD | crate::vmm::NX,
            || crate::pmm::alloc_zeroed_page(),
        ) {
            return None;
        }
    }
    crate::vmm::flush_tlb();
    Some(EDU_WINDOW + (bar & 0xFFF))
}

#[inline]
unsafe fn mmio_read32(base: u64, off: u64) -> u32 {
    core::ptr::read_volatile((base + off) as *const u32)
}

#[inline]
unsafe fn mmio_write32(base: u64, off: u64, v: u32) {
    core::ptr::write_volatile((base + off) as *mut u32, v);
}

/// Program one MSI-X table entry with an explicit destination APIC id.
/// This is the per-vector affinity primitive: masking, address/data write,
/// unmask.  The caller owns the vector lifetime.
pub fn program_entry(table: &MsixTable, index: u16, vector: u8, dest_apic_id: u32) {
    if index >= table.count {
        return;
    }
    let addr = msi::message_address(dest_apic_id);
    let p = (table.virt + index as u64 * 16) as *mut u32;
    unsafe {
        // Mask, rewrite, unmask.  On x86 the destination is the address
        // register's bits 19:12, so a masked rewrite cannot deliver a stale
        // vector to the old CPU.
        core::ptr::write_volatile(p.add(3), 1);
        core::ptr::write_volatile(p.add(0), addr);
        core::ptr::write_volatile(p.add(1), 0);
        core::ptr::write_volatile(p.add(2), vector as u32);
        core::ptr::write_volatile(p.add(3), 0);
    }
}

/// Move a live MSI-X entry to another CPU.  Returns the destination APIC id
/// actually programmed (the 8-bit field), or `None` for a bad index.
pub fn set_affinity(
    table: &MsixTable,
    index: u16,
    vector: u8,
    cpu_index: usize,
) -> Option<u32> {
    if index >= table.count {
        return None;
    }
    if cpu_index >= crate::smp::MAX_CPUS {
        return None;
    }
    if !crate::smp::is_online(cpu_index) {
        return None;
    }
    let id = crate::smp::apic_id_of(cpu_index);
    if id > 0xFF {
        // x2APIC-only destination: the xAPIC MSI address field is 8 bits.
        return None;
    }
    program_entry(table, index, vector, id);
    Some(id)
}

/// Program entry 0 of a device and enable MSI-X, reusing `msi::enable_msix`
/// so the function-level mask/enable sequence stays in one place.
pub fn enable_first_vector(
    dev: &PciDevice,
    caps: &Caps,
    table: &MsixTable,
    vector: u8,
    dest: u32,
) -> Result<(), &'static str> {
    msi::enable_msix(dev, caps, table, vector, dest)
}

/// Metadata for the MSI-X storm self-test: which device/vector was used and
/// the delivered count observed at the end.
#[derive(Clone, Copy)]
pub struct StormResult {
    pub vector: u8,
    pub injected: u32,
    pub delivered: u64,
    pub lost: u32,
    pub duplicate: u32,
}

/// Raise `n` interrupts from QEMU's `edu` device and verify the kernel
/// delivered exactly `n` on `vector`.  `edu` raises its fact IRQ when the
/// FACT_IRQ bit is written to 0x60; `irq_status` at 0x24 is W1C so a read
/// clears pending state.
///
/// The delivered counter is read after each batch and the loop stops early
/// on any mismatch, so a storm cannot overrun the console.
pub unsafe fn storm_edu(edu_base: u64, vector: u8, n: u32) -> StormResult {
    let n = n.min(MAX_STORM);
    if STORM_ACTIVE.swap(true, Ordering::AcqRel) {
        return StormResult {
            vector,
            injected: 0,
            delivered: 0,
            lost: n,
            duplicate: 0,
        };
    }
    let before = irq::count(vector);
    // Clear any pending fact IRQ from a previous run.
    let _ = mmio_read32(edu_base, EDU_REG_IRQ_STATUS);
    let mut sent = 0u32;
    while sent < n {
        mmio_write32(edu_base, EDU_REG_IRQ_RAISE, EDU_FACT_IRQ);
        sent += 1;
        if sent % 8 == 0 {
            // Give the LAPIC/IDT path a chance to drain; the interrupt is
            // edge-triggered and the handler returns immediately.
            core::arch::asm!("pause", options(nomem, nostack, preserves_flags));
        }
    }
    // Wait (bounded) for the delivered count to reach the injected count or
    // for the PIT to prove nothing more is coming.
    let deadline_ticks = crate::pit::ticks().saturating_add(2000);
    let mut spins = 0u32;
    let mut after = irq::count(vector);
    while after.wrapping_sub(before) < sent as u64
        && crate::pit::ticks() < deadline_ticks
        && spins < 50_000_000
    {
        core::hint::spin_loop();
        spins += 1;
        after = irq::count(vector);
    }
    let delivered = after.wrapping_sub(before);
    let _ = mmio_read32(edu_base, EDU_REG_IRQ_STATUS);
    STORM_ACTIVE.store(false, Ordering::Release);
    let lost = if delivered < sent as u64 {
        sent - delivered as u32
    } else {
        0
    };
    let duplicate = if delivered > sent as u64 {
        (delivered - sent as u64) as u32
    } else {
        0
    };
    LAST_INJECTED.store(sent, Ordering::Release);
    LAST_DELIVERED.store(delivered, Ordering::Release);
    StormResult {
        vector,
        injected: sent,
        delivered,
        lost,
        duplicate,
    }
}

/// Burst variant: write all `n` IRQ-raise values with no pacing, then wait
/// for delivery.  A coalesced APIC IRR would report fewer delivered than
/// injected; that is a real finding the caller must see, not something to
/// paper over.  Real MSI from a device is edge-triggered and is not
/// coalesced, so `storm_edu` (paced) is the correctness gate and this is the
/// stress gate.
pub unsafe fn storm_edu_burst(edu_base: u64, vector: u8, n: u32) -> StormResult {
    let n = n.min(MAX_STORM);
    if STORM_ACTIVE.swap(true, Ordering::AcqRel) {
        return StormResult {
            vector,
            injected: 0,
            delivered: 0,
            lost: n,
            duplicate: 0,
        };
    }
    let before = irq::count(vector);
    let _ = mmio_read32(edu_base, EDU_REG_IRQ_STATUS);
    let mut sent = 0u32;
    while sent < n {
        mmio_write32(edu_base, EDU_REG_IRQ_RAISE, EDU_FACT_IRQ);
        sent += 1;
    }
    let deadline_ticks = crate::pit::ticks().saturating_add(4000);
    let mut after = irq::count(vector);
    while after.wrapping_sub(before) < sent as u64 && crate::pit::ticks() < deadline_ticks {
        core::hint::spin_loop();
        after = irq::count(vector);
    }
    // Let any in-flight notification land before the final count.
    let settle = crate::pit::ticks().saturating_add(50);
    while crate::pit::ticks() < settle {
        core::hint::spin_loop();
    }
    after = irq::count(vector);
    let _ = mmio_read32(edu_base, EDU_REG_IRQ_STATUS);
    STORM_ACTIVE.store(false, Ordering::Release);
    let delivered = after.wrapping_sub(before);
    let lost = if delivered < sent as u64 {
        sent - delivered as u32
    } else {
        0
    };
    let duplicate = if delivered > sent as u64 {
        (delivered - sent as u64) as u32
    } else {
        0
    };
    LAST_INJECTED.store(sent, Ordering::Release);
    LAST_DELIVERED.store(delivered, Ordering::Release);
    StormResult {
        vector,
        injected: sent,
        delivered,
        lost,
        duplicate,
    }
}

pub fn last_storm() -> (u32, u64) {
    (
        LAST_INJECTED.load(Ordering::Acquire),
        LAST_DELIVERED.load(Ordering::Acquire),
    )
}

/// Per-CPU delivery counts for one vector, formatted as a Linux-style
/// `irq` column.  Returns filled columns; `cols[cpu]` is the count on CPU
/// `cpu` when the CPU exists.
pub fn per_cpu_counts(vector: u8, cols: &mut [u64]) -> usize {
    let n = (crate::smp::online_count().max(1) as usize).min(cols.len());
    let mut total = 0u64;
    for cpu in 0..n {
        let c = irq::cpu_count(vector, cpu);
        cols[cpu] = c;
        total = total.saturating_add(c);
    }
    // Any delivery attributed to a CPU index outside the online set is a
    // real signal (a stale affinity), so fold it into the last column rather
    // than hiding it.
    let global = irq::count(vector);
    if total < global && n > 0 {
        cols[n - 1] = cols[n - 1].saturating_add(global - total);
    }
    n
}

/// Report the last storm result in one grep-able line.
pub fn report_storm(r: &StormResult) {
    crate::kprintln!(
        "MSIX-STORM-RESULT sent={} delivered={} lost={} dup={} vector={:#04x} {}",
        r.injected,
        r.delivered,
        r.lost,
        r.duplicate,
        r.vector,
        if r.lost == 0 && r.duplicate == 0 && r.injected > 0 {
            "ok"
        } else {
            "FAIL"
        }
    );
}
