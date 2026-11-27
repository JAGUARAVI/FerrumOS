//! Programmable Interval Timer, monotonic ticks and TSC calibration.

use crate::idt::TrapFrame;
use crate::io::outb;
use core::sync::atomic::{AtomicU64, Ordering};

pub const HZ: u64 = 1000;

static TICKS: AtomicU64 = AtomicU64::new(0);
static TSC_HZ: AtomicU64 = AtomicU64::new(0);
static TSC_START: AtomicU64 = AtomicU64::new(0);
static TSC_AT_START: AtomicU64 = AtomicU64::new(0);

pub fn init() {
    let divisor: u16 = (1_193_182 / HZ) as u16;
    unsafe {
        outb(0x43, 0x34); // channel 0, lobyte/hibyte, mode 2
        outb(0x40, (divisor & 0xff) as u8);
        outb(0x40, (divisor >> 8) as u8);
    }
    crate::idt::enable_irq(0);
}

pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

/// Milliseconds since boot on a monotonic time base.
///
/// `TICKS` counts *delivered* IRQ0 interrupts.  The 8254 keeps pulsing while
/// the PIC already has the previous edge pending, so an IRQ that is not
/// serviced before the next period is lost permanently.  Under QEMU TCG the
/// tick handler is slow enough for that to happen constantly: measuring the
/// panel/`/bin/uptime` (this function) against host wall showed 0.54x real
/// time while the TSC extrapolation kept 0.92x, which is why the Settings
/// pane (vDSO monotonic) and the panel (this clock) disagreed by tens of
/// seconds in the same frame.
///
/// Once the TSC is calibrated, derive uptime from it and keep the tick count
/// only as the pre-calibration base.  The anchor is the PIT value at the
/// calibration sample, so the switch from ticks to TSC is continuous and
/// nothing that stored an earlier value sees the clock jump.
pub fn uptime_ms() -> u64 {
    let hz = TSC_HZ.load(Ordering::Relaxed);
    if hz == 0 {
        return TICKS.load(Ordering::Relaxed) * (1000 / HZ);
    }
    let base = TSC_AT_START.load(Ordering::Relaxed) * (1000 / HZ);
    let dt = unsafe { crate::cpu::read_tsc() }.wrapping_sub(TSC_START.load(Ordering::Relaxed));
    base.saturating_add((dt as u128 * 1000 / hz as u128) as u64)
}

pub fn on_irq(frame: &mut TrapFrame) {
    TICKS.fetch_add(1, Ordering::Relaxed);
    // Polled serial input keeps the headless console reliable even if the
    // firmware leaves the 16550 interrupt line in a strange state.
    crate::serial_input::poll();
    crate::virtio_input::poll();
    crate::usb::poll();
    crate::sched::on_tick(frame);
    // Only the BSP owns the PIT, so this cannot race with another printer.
    crate::smp::print_stats(ticks());
}

/// Calibrate the TSC against the PIT. Must run with interrupts enabled and
/// before user tasks start.
pub fn calibrate_tsc() {
    TSC_START.store(unsafe { crate::cpu::read_tsc() }, Ordering::Relaxed);
    TSC_AT_START.store(ticks(), Ordering::Relaxed);
    let target = ticks() + (HZ / 20); // 50 ms
    while ticks() < target {
        unsafe { crate::cpu::hlt() };
    }
    let end = unsafe { crate::cpu::read_tsc() };
    let start = TSC_START.load(Ordering::Relaxed);
    let elapsed_ticks = ticks() - TSC_AT_START.load(Ordering::Relaxed);
    if elapsed_ticks > 0 {
        let hz = (end.wrapping_sub(start)) * HZ / elapsed_ticks;
        TSC_HZ.store(hz, Ordering::Relaxed);
    }
}

pub fn tsc_hz() -> u64 {
    TSC_HZ.load(Ordering::Relaxed)
}

pub fn tsc() -> u64 {
    unsafe { crate::cpu::read_tsc() }
}
