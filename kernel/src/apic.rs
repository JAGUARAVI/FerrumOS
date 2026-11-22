//! Local APIC (xAPIC MMIO) access, timer calibration and IPIs.
//!
//! Scope: xAPIC only.  `force_xapic()` leaves x2APIC mode (if firmware
//! enabled it) so every register access is a 32-bit volatile MMIO access to
//! the page named by IA32_APIC_BASE.  IOAPIC routing lives in `ioapic.rs`,
//! MSI/MSI-X in `msi.rs`; x2APIC/MSR register access and IOMMU interrupt
//! remapping remain out of scope.  See `docs/IRQ.md`.

use crate::cpu;
use crate::pit;
use crate::vmm;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

pub const MSR_APIC_BASE: u32 = 0x1b;
pub const MSR_X2APIC_EOI: u32 = 0x80b;

/// MMIO offsets inside the local APIC page.
pub const REG_ID: u32 = 0x020;
pub const REG_VERSION: u32 = 0x030;
pub const REG_TPR: u32 = 0x080;
pub const REG_EOI: u32 = 0x0b0;
pub const REG_SVR: u32 = 0x0f0;
pub const REG_ESR: u32 = 0x280;
pub const REG_LVT_TIMER: u32 = 0x320;
pub const REG_LVT_LINT0: u32 = 0x350;
pub const REG_LVT_LINT1: u32 = 0x360;
pub const REG_LVT_ERROR: u32 = 0x370;
pub const REG_TIMER_INIT: u32 = 0x380;
pub const REG_TIMER_CUR: u32 = 0x390;
pub const REG_TIMER_DIV: u32 = 0x3e0;
pub const REG_ICR_LOW: u32 = 0x300;
pub const REG_ICR_HIGH: u32 = 0x310;
pub const REG_ISR: u32 = 0x100;
pub const REG_IRR: u32 = 0x200;

pub const VEC_TIMER: u8 = 0x41;
pub const VEC_RESCHED: u8 = 0xf1;
pub const VEC_TLB: u8 = 0xf2;
pub const VEC_SPURIOUS: u8 = 0xff;

const LVT_MASKED: u32 = 1 << 16;
const LVT_PERIODIC: u32 = 1 << 17;
const ICR_LEVEL_ASSERT: u32 = 1 << 14;
const ICR_LEVEL_TRIGGER: u32 = 1 << 15;
const ICR_DM_INIT: u32 = 0x00500;
const ICR_DM_SIPI: u32 = 0x00600;
const ICR_PENDING: u32 = 1 << 12;
const ICR_DEST_SELF: u32 = 1 << 18;

static BASE: AtomicU64 = AtomicU64::new(0);
static UNCACHED: AtomicBool = AtomicBool::new(false);

/// Physical-address mask for a paging-structure entry (bits 12..51).
const PTE_ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;

#[inline]
fn addr(off: u32) -> *mut u32 {
    (BASE.load(Ordering::Relaxed) + off as u64) as *mut u32
}

/// Find the leaf PTE/PDE that maps `va` in the kernel PML4.  The identity map
/// uses 2 MiB pages below 8 GiB and 1 GiB pages above it; both are handled.
unsafe fn leaf_entry(va: u64) -> Option<*mut u64> {
    if !vmm::enabled() {
        return None;
    }
    let pml4 = vmm::kernel_pml4();
    let e0 = pml4.entries[vmm::pml4_index(va)];
    if e0 & vmm::PRESENT == 0 {
        return None;
    }
    let pdpt = &mut *(vmm::phys_to_virt(e0 & PTE_ADDR_MASK) as *mut vmm::PageTable);
    let e1 = pdpt.entries[vmm::pdpt_index(va)];
    if e1 & vmm::PRESENT == 0 {
        return None;
    }
    if e1 & vmm::HUGE != 0 {
        return Some(&mut pdpt.entries[vmm::pdpt_index(va)] as *mut u64);
    }
    let pd = &mut *(vmm::phys_to_virt(e1 & PTE_ADDR_MASK) as *mut vmm::PageTable);
    let e2 = pd.entries[vmm::pd_index(va)];
    if e2 & vmm::PRESENT == 0 {
        return None;
    }
    if e2 & vmm::HUGE != 0 {
        return Some(&mut pd.entries[vmm::pd_index(va)] as *mut u64);
    }
    let pt = &mut *(vmm::phys_to_virt(e2 & PTE_ADDR_MASK) as *mut vmm::PageTable);
    let e3 = pt.entries[vmm::pt_index(va)];
    if e3 & vmm::PRESENT == 0 {
        return None;
    }
    Some(&mut pt.entries[vmm::pt_index(va)] as *mut u64)
}

/// Mark the 4 KiB page containing `base` uncached (PCD|PWT) in the kernel
/// identity map.  The identity map is supervisor-only already; this only adds
/// the cacheability bits required for memory-mapped APIC registers.  Returns
/// false if the page is not mapped or `vmm` is not ready.
pub unsafe fn mark_page_uncached(base: u64) -> bool {
    let va = base & !0xfff;
    let Some(entry) = leaf_entry(va) else {
        return false;
    };
    *entry |= vmm::PCD | vmm::PWT;
    vmm::flush_page(va);
    true
}

#[inline]
pub fn read(off: u32) -> u32 {
    unsafe { core::ptr::read_volatile(addr(off)) }
}

#[inline]
pub fn write(off: u32, value: u32) {
    unsafe { core::ptr::write_volatile(addr(off), value) }
}

/// Read IA32_APIC_BASE, leave x2APIC mode and enable the xAPIC MMIO mapping.
/// Returns the MMIO physical base (also stored globally).
pub unsafe fn force_xapic() -> u64 {
    let mut v = cpu::rdmsr(MSR_APIC_BASE);
    // bit 10: x2APIC mode enable, bit 11: global APIC enable, bits 12..: base.
    if v & (1 << 10) != 0 {
        v &= !(1u64 << 10);
        cpu::wrmsr(MSR_APIC_BASE, v);
    }
    if v & (1 << 11) == 0 {
        v |= 1u64 << 11;
        cpu::wrmsr(MSR_APIC_BASE, v);
    }
    let mut base = v & 0x0000_0000_ffff_f000;
    if base == 0 {
        base = crate::acpi::local_apic_base();
    }
    BASE.store(base, Ordering::Relaxed);
    // The kernel identity map covers MMIO with normal WB attributes.  The
    // local APIC page must be uncached; mark it before the first register
    // access.  This is idempotent and every CPU may execute it.
    let ok = mark_page_uncached(base);
    UNCACHED.store(ok, Ordering::Relaxed);
    base
}

pub fn base() -> u64 {
    BASE.load(Ordering::Relaxed)
}

/// True once `force_xapic` has installed a non-zero MMIO base.  Callers that
/// only format diagnostics must not touch LAPIC registers before this.
pub fn initialized() -> bool {
    BASE.load(Ordering::Relaxed) != 0
}

/// True when the local-APIC page was successfully marked uncached in the
/// kernel identity map.
pub fn page_uncached() -> bool {
    UNCACHED.load(Ordering::Relaxed)
}

/// True after the APIC software-enable bit was set in the SVR.
pub fn software_enabled() -> bool {
    initialized() && (svr() & 0x100) != 0
}

pub fn id() -> u32 {
    if !initialized() {
        return 0;
    }
    read(REG_ID) >> 24
}

pub fn version() -> u32 {
    if !initialized() {
        return 0;
    }
    read(REG_VERSION)
}

pub fn svr() -> u32 {
    if !initialized() {
        return 0;
    }
    read(REG_SVR)
}

pub fn tpr() -> u32 {
    if !initialized() {
        return 0;
    }
    read(REG_TPR)
}

/// In-service register: non-zero bits mean an interrupt is still in service
/// (usually a missing EOI).
pub fn isr() -> u32 {
    if !initialized() {
        return 0;
    }
    read(REG_ISR)
}

/// Pending interrupt register.
pub fn irr() -> u32 {
    if !initialized() {
        return 0;
    }
    read(REG_IRR)
}

/// Queue a fixed-delivery self-IPI.  Used by `irq test` to exercise the
/// allocated-vector IDT path and the EOI bookkeeping.
pub fn send_self_ipi(vector: u8) -> bool {
    if !initialized() {
        return false;
    }
    send_ipi(0, ICR_DEST_SELF | vector as u32)
}

/// Enable this CPU's local APIC and route spurious interrupts to the benign
/// stub in `idt.rs`.  LINT0/LINT1 are left untouched: on the BSP LINT0 is the
/// 8259 PIC's ExtINT input and masking it would silently stop PIT ticks.
pub fn init_local() {
    // Flat model, all priorities accepted.
    write(REG_TPR, 0);
    write(REG_LVT_ERROR, LVT_MASKED | 0xfe);
    write(REG_ESR, 0);
    write(REG_ESR, 0);
    // Spurious vector 0xff, APIC software enable.
    write(REG_SVR, 0x100 | VEC_SPURIOUS as u32);
    let _ = read(REG_SVR);
}

/// Mask the legacy PIC inputs on an AP (the PIC is private to the BSP).
pub fn mask_lints() {
    write(REG_LVT_LINT0, LVT_MASKED | 0x700);
    write(REG_LVT_LINT1, LVT_MASKED | 0x400);
}

/// On the BSP, route LINT0 as ExtINT and unmask it.  Without this, enabling
/// the local APIC takes the 8259 PIC's output away from the CPU's INTR pin
/// and silently kills IRQ0 (PIT) and every other legacy IRQ.
pub fn connect_pic() {
    write(REG_LVT_LINT0, 0x700); // ExtINT, unmasked
    write(REG_LVT_LINT1, LVT_MASKED | 0x400);
}

pub fn eoi() {
    write(REG_EOI, 0);
}

/// Busy-wait using the BSP's PIT tick counter.  Only used during CPU
/// bring-up, where interrupts may be disabled on the calling CPU.
fn wait_ms(ms: u64) {
    // Prefer the TSC: AP bring-up runs while interrupts may be disabled, in
    // which case the BSP-owned PIT tick counter cannot advance.
    let hz = pit::tsc_hz();
    if hz != 0 {
        let start = unsafe { cpu::read_tsc() };
        let limit = hz.saturating_mul(ms) / 1000;
        while unsafe { cpu::read_tsc() }.wrapping_sub(start) < limit {
            unsafe { cpu::pause() };
        }
        return;
    }
    let target = pit::ticks() + ms;
    while pit::ticks() < target {
        unsafe { cpu::pause() };
    }
}

fn wait_icr_idle() -> bool {
    // Bounded by iterations, not PIT ticks: IPIs are also sent from APs with
    // interrupts disabled, where the BSP-owned PIT tick cannot advance on
    // this CPU in the middle of a spin.
    for _ in 0..2_000_000u32 {
        if read(REG_ICR_LOW) & ICR_PENDING == 0 {
            return true;
        }
        unsafe { cpu::pause() };
    }
    false
}

/// Send a raw ICR command to one APIC ID.  Waits for delivery with a timeout.
/// xAPIC destination IDs are 8 bits; IDs above 255 (and the broadcast ID
/// 0xff, which cannot name a single CPU) are rejected rather than truncated.
pub fn send_ipi(apic_id: u32, low: u32) -> bool {
    if !initialized() || apic_id >= 0xff {
        return false;
    }
    if !wait_icr_idle() {
        return false;
    }
    write(REG_ICR_HIGH, apic_id << 24);
    write(REG_ICR_LOW, low);
    wait_icr_idle()
}

/// INIT assertion: level-triggered, assert.  The CPU enters the wait-for-SIPI
/// state; the BSP only starts one AP at a time, so a short fixed delay is
/// enough to let the INIT be accepted.
pub fn send_init(apic_id: u32) -> bool {
    let ok = send_ipi(apic_id, ICR_DM_INIT | ICR_LEVEL_ASSERT | ICR_LEVEL_TRIGGER);
    if !ok {
        return false;
    }
    wait_ms(10);
    true
}

/// STARTUP IPI: vector is the real-mode CS page (physical vector << 12).
pub fn send_sipi(apic_id: u32, vector: u8) -> bool {
    send_ipi(apic_id, ICR_DM_SIPI | vector as u32)
}

pub fn send_resched_ipi(apic_id: u32) -> bool {
    send_ipi(apic_id, VEC_RESCHED as u32)
}

/// TLB-shootdown IPI: the target reloads CR3 (or INVPCID) and acknowledges
/// through `smp::PerCpu.tlb_ack`.
pub fn send_tlb_ipi(apic_id: u32) -> bool {
    send_ipi(apic_id, VEC_TLB as u32)
}

/// Calibrate this CPU's APIC timer against the invariant TSC over ~50 ms.
/// Returns the number of APIC timer ticks per millisecond (0 if the timer is
/// dead).  The TSC frequency itself is measured against the PIT at boot, so
/// the AP does not need to receive the BSP-owned PIT interrupt.  Interrupts
/// must be disabled and the LVT timer masked during calibration.
pub unsafe fn calibrate_timer() -> u32 {
    let hz = pit::tsc_hz();
    if hz == 0 {
        return 0;
    }
    // Divide by 1 (code 0b1011) for the finest resolution.
    write(REG_TIMER_DIV, 0x0b);
    write(REG_LVT_TIMER, LVT_MASKED | VEC_TIMER as u32);
    let start_tsc = cpu::read_tsc();
    write(REG_TIMER_INIT, 0xffff_ffff);
    let window = hz / 20; // nominal 50 ms
    while cpu::read_tsc().wrapping_sub(start_tsc) < window {
        cpu::pause();
    }
    let elapsed_tsc = cpu::read_tsc().wrapping_sub(start_tsc);
    let current = read(REG_TIMER_CUR);
    write(REG_TIMER_INIT, 0);
    let delta = 0xffff_ffffu32.wrapping_sub(current);
    if delta == 0 || elapsed_tsc == 0 {
        return 0;
    }
    // Use the measured TSC window, not the nominal 50 ms: a TCG host can
    // deschedule the vCPU long enough for the loop to overshoot.
    let elapsed_us = (elapsed_tsc.saturating_mul(1_000_000) / hz).max(1);
    let per_ms = ((delta as u64 * 1000) / elapsed_us).min(u32::MAX as u64) as u32;
    crate::smp::this_cpu()
        .timer_per_ms
        .store(per_ms, Ordering::Relaxed);
    per_ms
}

/// Program a periodic local APIC timer.  `hz` is the scheduler tick rate.
pub fn start_timer(hz: u32) {
    let per_ms = crate::smp::this_cpu().timer_per_ms.load(Ordering::Relaxed);
    if per_ms == 0 || hz == 0 {
        return;
    }
    let count = per_ms.saturating_mul(1000 / hz).max(16);
    write(REG_TIMER_DIV, 0x0b);
    write(REG_LVT_TIMER, LVT_PERIODIC | VEC_TIMER as u32);
    write(REG_TIMER_INIT, count);
}

pub fn stop_timer() {
    write(REG_TIMER_INIT, 0);
    write(REG_LVT_TIMER, LVT_MASKED | VEC_TIMER as u32);
}

pub fn timer_per_ms() -> u32 {
    crate::smp::this_cpu().timer_per_ms.load(Ordering::Relaxed)
}
