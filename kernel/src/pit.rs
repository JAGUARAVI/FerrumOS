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

/// Monotonic milliseconds on the same base as [`uptime_ms`] and Linux
/// `CLOCK_MONOTONIC`.
///
/// This deliberately does not return the raw IRQ0 delivery count.  Under TCG
/// the 8254 can lose periodic edges, so `TICKS` advances at ~0.54x real time
/// while the TSC base advances at ~0.92x.  A relative timeout converted with
/// the raw count but measured by `CLOCK_MONOTONIC` therefore expires early
/// (the SysV `semtimedop` 120 ms -> 76 ms failure).  Every deadline and every
/// comparison must use this clock.
#[inline]
pub fn ticks() -> u64 {
    uptime_ms()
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
#[inline]
pub fn uptime_ms() -> u64 {
    let hz = TSC_HZ.load(Ordering::Relaxed);
    if hz == 0 {
        return TICKS.load(Ordering::Relaxed) * (1000 / HZ);
    }
    let base = TSC_AT_START.load(Ordering::Relaxed) * (1000 / HZ);
    let dt = unsafe { crate::cpu::read_tsc() }.wrapping_sub(TSC_START.load(Ordering::Relaxed));
    // Split the conversion so a long uptime cannot overflow `dt * 1000`, and
    // keep it 64-bit: every PIT tick calls this through `ticks()`.
    let ms = (dt / hz) * 1000 + (dt % hz) * 1000 / hz;
    base.saturating_add(ms)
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
    // Sample the start with interrupts masked so a PIT edge cannot land
    // between the TSC read and the tick read and skew the ratio.  Calibration
    // runs before TSC_HZ is set, so `ticks()` is the raw fallback here; use
    // TICKS directly to make that explicit.
    let flags = unsafe { crate::cpu::save_and_disable() };
    TSC_START.store(unsafe { crate::cpu::read_tsc() }, Ordering::Relaxed);
    let start_ticks = TICKS.load(Ordering::Relaxed);
    TSC_AT_START.store(start_ticks, Ordering::Relaxed);
    unsafe { crate::cpu::restore_flags(flags) };
    let target = start_ticks + (HZ / 20); // 50 ms
    while TICKS.load(Ordering::Relaxed) < target {
        unsafe { crate::cpu::hlt() };
    }
    // End the sample atomically as well: mask the next edge before reading
    // the TSC and the delivered-tick count it is paired with.
    let flags = unsafe { crate::cpu::save_and_disable() };
    let end = unsafe { crate::cpu::read_tsc() };
    let elapsed_ticks = TICKS.load(Ordering::Relaxed).saturating_sub(start_ticks);
    unsafe { crate::cpu::restore_flags(flags) };
    if elapsed_ticks > 0 {
        let start = TSC_START.load(Ordering::Relaxed);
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
