//! Interrupt vector accounting, legacy source policy and `irq` diagnostics.
//!
//! The IDT has three interrupt populations once IOAPIC and MSI/MSI-X are
//! enabled:
//!
//! * 32..48: legacy ISA vectors.  A vector can be fed by the 8259 PIC
//!   (`Source::Pic`, the PIT stays here) or by an IOAPIC redirection entry
//!   (`Source::Ioapic`, ISA IRQ1/4/12 in this milestone).
//! * 0x60..0x7f: device/MSI vectors installed by `msi.rs`.  One vector is
//!   reserved for the `irq test` self-IPI.
//! * 0x41/0xf1/0xf2/0xff: LAPIC timer, reschedule and TLB IPIs, spurious.
//!
//! Every delivered vector increments a per-vector counter.  The `irq` shell
//! command reports those counters, the legacy routing mode and the live LAPIC
//! ISR/IRR so a stuck in-service bit (a missing EOI) is visible.

use crate::sync::IrqSpinLock;
use core::sync::atomic::{AtomicU8, AtomicU16, AtomicU64, Ordering};

pub const LEGACY_VECTOR_BASE: u8 = 32;
pub const MSI_VECTOR_BASE: u8 = 0x60;
pub const MSI_VECTOR_END: u8 = 0x7f;
/// Reserved for `irq test` (self-IPI).  It is inside the MSI stub range, but
/// never handed out by the allocator.
pub const SELFTEST_VECTOR: u8 = 0x7e;

pub const MODE_PIC: u8 = 0;
pub const MODE_IOAPIC: u8 = 1;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Source {
    Unused = 0,
    Pic = 1,
    Ioapic = 2,
    Msi = 3,
    Timer = 4,
    Resched = 5,
    Tlb = 6,
    Spurious = 7,
}

impl Source {
    fn from_u8(v: u8) -> Source {
        match v {
            1 => Source::Pic,
            2 => Source::Ioapic,
            3 => Source::Msi,
            4 => Source::Timer,
            5 => Source::Resched,
            6 => Source::Tlb,
            7 => Source::Spurious,
            _ => Source::Unused,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Source::Pic => "pic",
            Source::Ioapic => "ioapic",
            Source::Msi => "msi",
            Source::Timer => "timer",
            Source::Resched => "resched",
            Source::Tlb => "tlb",
            Source::Spurious => "spurious",
            Source::Unused => "unused",
        }
    }
}

static VECTOR_SOURCE: [AtomicU8; 256] = [const { AtomicU8::new(0) }; 256];
static VECTOR_COUNT: [AtomicU64; 256] = [const { AtomicU64::new(0) }; 256];
/// Per-CPU delivered-vector counts.  `/proc/interrupts` is a per-CPU table on
/// Linux, and a single global counter cannot honestly fill those columns on an
/// SMP machine.  `note` runs in interrupt context; the current CPU index is a
/// per-CPU load already paid by the entry path.
static VECTOR_CPU_COUNT: [[AtomicU64; 256]; crate::smp::MAX_CPUS] =
    [const { [const { AtomicU64::new(0) }; 256] }; crate::smp::MAX_CPUS];
static REQUESTED: AtomicU16 = AtomicU16::new(0);
static EOI_COUNT: AtomicU64 = AtomicU64::new(0);
static MODE: AtomicU8 = AtomicU8::new(MODE_PIC);
static ALLOC_LOCK: IrqSpinLock = IrqSpinLock::new();
static NAME_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut VECTOR_NAME: [&'static str; 256] = [""; 256];

pub fn init() {
    for irq in 0..16u8 {
        VECTOR_SOURCE[(LEGACY_VECTOR_BASE + irq) as usize]
            .store(Source::Pic as u8, Ordering::Relaxed);
    }
    set_source(crate::apic::VEC_TIMER, Source::Timer);
    set_source(crate::apic::VEC_RESCHED, Source::Resched);
    set_source(crate::apic::VEC_TLB, Source::Tlb);
    set_source(crate::apic::VEC_SPURIOUS, Source::Spurious);
    set_name(crate::apic::VEC_TIMER, "lapic-timer");
    set_name(crate::apic::VEC_RESCHED, "resched-ipi");
    set_name(crate::apic::VEC_TLB, "tlb-ipi");
    set_name(crate::apic::VEC_SPURIOUS, "lapic-spurious");
    // Reserve the self-IPI vector so `alloc_vector` never hands it out.
    VECTOR_SOURCE[SELFTEST_VECTOR as usize].store(Source::Msi as u8, Ordering::Relaxed);
    set_name(SELFTEST_VECTOR, "self-test");
}

fn set_source(vector: u8, source: Source) {
    VECTOR_SOURCE[vector as usize].store(source as u8, Ordering::Release);
}

pub fn source(vector: u64) -> Source {
    Source::from_u8(VECTOR_SOURCE[(vector & 0xff) as usize].load(Ordering::Acquire))
}

pub fn set_legacy_source(irq: u8, source: Source) {
    if irq < 16 {
        set_source(LEGACY_VECTOR_BASE + irq, source);
    }
}

pub fn legacy_source(irq: u8) -> Source {
    if irq < 16 {
        source((LEGACY_VECTOR_BASE + irq) as u64)
    } else {
        Source::Unused
    }
}

pub fn note(vector: u64) {
    let v = (vector & 0xff) as usize;
    VECTOR_COUNT[v].fetch_add(1, Ordering::Relaxed);
    let cpu = crate::smp::this_cpu().index.load(Ordering::Relaxed) as usize;
    if cpu < crate::smp::MAX_CPUS {
        VECTOR_CPU_COUNT[cpu][v].fetch_add(1, Ordering::Relaxed);
    }
}

/// Deliveries of `vector` observed on `cpu`.  The sum over CPUs equals
/// [`count`]; `/proc/interrupts` prints one column per online CPU.
pub fn cpu_count(vector: u8, cpu: usize) -> u64 {
    if cpu >= crate::smp::MAX_CPUS {
        return 0;
    }
    VECTOR_CPU_COUNT[cpu][vector as usize].load(Ordering::Relaxed)
}

pub fn note_eoi() {
    EOI_COUNT.fetch_add(1, Ordering::Relaxed);
}

pub fn count(vector: u8) -> u64 {
    VECTOR_COUNT[vector as usize].load(Ordering::Relaxed)
}

pub fn eoi_count() -> u64 {
    EOI_COUNT.load(Ordering::Relaxed)
}

/// Total delivered interrupt vectors, summed over every IDT entry.  This is
/// the first number in Linux's `/proc/stat` `intr` line.
pub fn total_count() -> u64 {
    let mut n = 0u64;
    for v in VECTOR_COUNT.iter() {
        n = n.saturating_add(v.load(Ordering::Relaxed));
    }
    n
}

pub fn mode() -> u8 {
    MODE.load(Ordering::Acquire)
}

pub fn set_mode(mode: u8) {
    MODE.store(mode, Ordering::Release);
}

pub fn set_name(vector: u8, name: &'static str) {
    let _g = NAME_LOCK.lock();
    unsafe {
        VECTOR_NAME[vector as usize] = name;
    }
}

pub fn name(vector: u8) -> &'static str {
    let _g = NAME_LOCK.lock();
    unsafe { VECTOR_NAME[vector as usize] }
}

/// Claim a free MSI vector.  Returns `None` when the 30-vector pool is
/// exhausted (0x7e is reserved for `irq test`).
pub fn alloc_vector(name: &'static str) -> Option<u8> {
    let _g = ALLOC_LOCK.lock();
    let mut v = MSI_VECTOR_BASE;
    while v <= MSI_VECTOR_END {
        if v != SELFTEST_VECTOR
            && VECTOR_SOURCE[v as usize].load(Ordering::Acquire) == Source::Unused as u8
        {
            VECTOR_SOURCE[v as usize].store(Source::Msi as u8, Ordering::Release);
            set_name_locked(v, name);
            return Some(v);
        }
        v += 1;
    }
    None
}

fn set_name_locked(vector: u8, name: &'static str) {
    let _g = NAME_LOCK.lock();
    unsafe {
        VECTOR_NAME[vector as usize] = name;
    }
}

pub fn free_vector(vector: u8) {
    if vector >= MSI_VECTOR_BASE && vector <= MSI_VECTOR_END && vector != SELFTEST_VECTOR {
        set_source(vector, Source::Unused);
        set_name(vector, "");
    }
}

pub fn requested(irq: u8) -> bool {
    irq < 16 && REQUESTED.load(Ordering::Acquire) & (1 << irq) != 0
}

/// Driver-requested legacy line state.  The PIC/IOAPIC choice is applied by
/// `ioapic::apply_irq`; until IOAPIC init this is exactly the old PIC path.
pub fn enable_irq(irq: u8) {
    if irq >= 16 {
        return;
    }
    REQUESTED.fetch_or(1 << irq, Ordering::AcqRel);
    crate::ioapic::apply_irq(irq);
}

pub fn disable_irq(irq: u8) {
    if irq >= 16 {
        return;
    }
    REQUESTED.fetch_and(!(1 << irq), Ordering::AcqRel);
    crate::ioapic::apply_irq(irq);
}

/// Rescan an MSI-X/MSI table after QEMU has rewritten it (the `edu` storm
/// test writes the table through a mapped BAR).
pub fn rescan_msix() {
    // No cached table exists in `irq`; the caller re-reads through `msi`.
}

pub fn msi_vectors() -> u32 {
    let mut n = 0;
    for v in MSI_VECTOR_BASE..=MSI_VECTOR_END {
        if source(v as u64) == Source::Msi && !name(v).is_empty() {
            n += 1;
        }
    }
    n
}

fn print_legacy() {
    for irq in 0..16u8 {
        let src = legacy_source(irq);
        let vector = LEGACY_VECTOR_BASE + irq;
        if let Some(route) = crate::ioapic::route_for_irq(irq) {
            crate::kprintln!(
                "irq: irq {:>2} gsi {:>3} vec {:#04x} {}{} src={}{} count={}",
                irq,
                route.gsi,
                vector,
                if route.active_low { "active-low" } else { "active-high" },
                if route.level { " level" } else { " edge" },
                src.as_str(),
                if route.masked { " (ioapic masked)" } else { "" },
                count(vector)
            );
        } else if crate::ioapic::ready() || src != Source::Unused {
            crate::kprintln!(
                "irq: irq {:>2} gsi {:>3} vec {:#04x} src={} count={}",
                irq,
                irq,
                vector,
                src.as_str(),
                count(vector)
            );
        }
    }
}

fn print_msi() {
    for v in MSI_VECTOR_BASE..=MSI_VECTOR_END {
        if source(v as u64) == Source::Msi && !name(v).is_empty() {
            crate::kprintln!("msi: vec {:#04x} {:<10} count={}", v, name(v), count(v));
        }
    }
}

fn print_lapic() {
    if !crate::apic::initialized() {
        crate::kprintln!("lapic: not enabled (PIC/PIT only)");
        return;
    }
    crate::kprintln!(
        "lapic: id={} base={:#x} svr={:#010x} tpr={:#010x} isr={:#010x} irr={:#010x} eoi={}",
        crate::apic::id(),
        crate::apic::base(),
        crate::apic::svr(),
        crate::apic::tpr(),
        crate::apic::isr(),
        crate::apic::irr(),
        eoi_count()
    );
}

fn usage() {
    crate::kprintln!("usage: irq [info|vectors|reset|legacy|poll|test|on|off]");
    crate::kprintln!("  irq legacy  route ISA IRQ1/4/12 through the IOAPIC (default)");
    crate::kprintln!("  irq poll    mask IOAPIC routes and serve those lines from the PIC");
    crate::kprintln!("  irq test    self-IPI through an allocated MSI vector");
    crate::kprintln!("  irq on|off  enable/mask the NIC's one MSI-X vector (packets stay polled)");
}

fn print_nic() {
    let (driver, s) = crate::net::nic_irq_info();
    if driver == "none" {
        crate::kprintln!("nic: no supported NIC");
    } else if !s.msix_supported {
        crate::kprintln!("nic: {} no MSI-X capability (polled)", driver);
    } else if s.enabled {
        crate::kprintln!(
            "nic: {} msix vector={:#04x} vectors={} count={} cause_count={} eoi_total={} causes={:#010x} link={}",
            driver,
            s.vector,
            s.msix_vectors,
            s.vector_count,
            s.cause_count,
            eoi_count(),
            s.causes,
            s.link_events
        );
    } else {
        crate::kprintln!(
            "nic: {} msix masked (vector={:#04x} vectors={} count={} cause_count={} eoi_total={}); polled fallback",
            driver,
            s.vector,
            s.msix_vectors,
            s.vector_count,
            s.cause_count,
            eoi_count()
        );
    }
}

fn nic_irq(on: bool) {
    match crate::net::nic_irq_set(on) {
        Ok(s) if !s.msix_supported => crate::kprintln!(
            "irq: nic {} MSI-X unavailable (no capability); polled fallback active",
            crate::net::driver_name()
        ),
        Ok(s) => {
            if on && s.enabled {
                crate::kprintln!(
                    "irq: nic {} MSI-X on vector={:#04x} vectors={} count={} eoi_total={}",
                    crate::net::driver_name(),
                    s.vector,
                    s.msix_vectors,
                    s.vector_count,
                    eoi_count()
                );
            } else {
                crate::kprintln!("irq: nic MSI-X masked; polled fallback active");
            }
        }
        Err(e) => crate::kprintln!(
            "irq: nic MSI-X unavailable ({}); polled fallback active",
            e
        ),
    }
}

fn command(args: &[&str]) {
    match args.first().copied() {
        None | Some("info") => {
            crate::kprintln!(
                "irq: mode={} msi_vectors={} eoi={}",
                if mode() == MODE_IOAPIC { "legacy" } else { "poll" },
                msi_vectors(),
                eoi_count()
            );
            crate::ioapic::print_info();
            print_legacy();
            print_msi();
            print_nic();
            print_lapic();
        }
        Some("vectors") => {
            print_legacy();
            print_msi();
            for v in 0..=255u8 {
                if count(v) != 0 && source(v as u64) == Source::Unused {
                    crate::kprintln!("vec {:#04x} count={} src=unknown", v, count(v));
                }
            }
            print_lapic();
        }
        Some("reset") => {
            for c in VECTOR_COUNT.iter() {
                c.store(0, Ordering::Relaxed);
            }
            EOI_COUNT.store(0, Ordering::Relaxed);
            crate::nvme::reset_irq_stats();
            crate::net::nic_irq_reset();
            crate::kprintln!("irq: counters reset");
        }
        Some("legacy") => {
            if crate::ioapic::set_mode(true) {
                crate::kprintln!(
                    "irq: mode=legacy ioapic_routes={} (PIC lines masked where routed)",
                    crate::ioapic::route_count()
                );
            } else {
                crate::kprintln!("irq: mode=poll (IOAPIC routing unavailable)");
            }
        }
        Some("poll") => {
            crate::ioapic::set_mode(false);
            crate::kprintln!("irq: mode=poll (IOAPIC redirection entries masked)");
        }
        Some("test") => self_test(),
        Some("on") => nic_irq(true),
        Some("off") => nic_irq(false),
        Some(other) => {
            crate::kprintln!("irq: unknown subcommand '{}'", other);
            usage();
        }
    }
}

/// Send an MSI vector to ourselves with an empty delivery path.  This proves
/// IDT installation, dispatch, EOI and the LAPIC ISR bookkeeping without
/// relying on a device.
fn self_test() {
    if !crate::apic::initialized() {
        crate::kprintln!("irq test: local APIC is not enabled");
        return;
    }
    let vec = SELFTEST_VECTOR;
    let before = count(vec);
    crate::kprintln!(
        "irq test: entry if={} isr={:#010x} irr={:#010x}",
        if crate::cpu::interrupts_enabled() { 1 } else { 0 },
        crate::apic::isr(),
        crate::apic::irr()
    );
    if !crate::apic::send_self_ipi(vec) {
        crate::kprintln!("irq test: self-IPI could not be queued");
        return;
    }
    let hz = crate::pit::tsc_hz().max(1);
    let start = crate::pit::tsc();
    while count(vec) == before && crate::pit::tsc().wrapping_sub(start) < hz / 10 {
        unsafe { crate::cpu::pause() };
    }
    crate::kprintln!(
        "irq test: self-IPI vec {:#04x} count={} (delta {}), eoi={}, isr={:#010x}, if={}",
        vec,
        count(vec),
        count(vec).saturating_sub(before),
        eoi_count(),
        crate::apic::isr(),
        if crate::cpu::interrupts_enabled() { 1 } else { 0 }
    );
}

/// Shell entry point, called with the arguments after `irq`.
pub fn shell(args: &[&str]) {
    command(args);
}
