//! Interrupt-safe spinlock for a single-CPU kernel.
//! All kernel critical sections that can be reached from IRQ context use this.

use crate::cpu;
use core::sync::atomic::{AtomicBool, Ordering};

pub struct IrqSpinLock {
    locked: AtomicBool,
}

pub struct IrqGuard<'a> {
    lock: &'a IrqSpinLock,
    flags: u64,
}

impl IrqSpinLock {
    pub const fn new() -> Self {
        Self {
            locked: AtomicBool::new(false),
        }
    }

    pub fn lock(&self) -> IrqGuard<'_> {
        let flags = unsafe { cpu::save_and_disable() };
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            unsafe { cpu::pause() };
        }
        IrqGuard { lock: self, flags }
    }

    /// Try without touching interrupt state (caller already disabled them).
    pub unsafe fn lock_raw(&self) -> IrqGuard<'_> {
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            cpu::pause();
        }
        IrqGuard {
            lock: self,
            flags: 1 << 9,
        }
    }

    /// Try to take the lock without blocking.  Returns `None` when another
    /// context holds it.  The console's DRM text sink uses this: a virtio
    /// transfer may wait on the control queue, and the console must never
    /// spin behind a DRM ioctl holder that may itself be printing.
    pub fn try_lock(&self) -> Option<IrqGuard<'_>> {
        let flags = unsafe { cpu::save_and_disable() };
        match self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        {
            Ok(_) => Some(IrqGuard { lock: self, flags }),
            Err(_) => {
                unsafe { cpu::restore_flags(flags) };
                None
            }
        }
    }

    pub fn is_locked(&self) -> bool {
        self.locked.load(Ordering::Relaxed)
    }
}

impl Drop for IrqGuard<'_> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
        unsafe { cpu::restore_flags(self.flags) };
    }
}

unsafe impl Sync for IrqSpinLock {}

/// Plain spinlock that leaves the interrupt flag alone.  Used by drivers that
/// must sleep (`hlt`) while waiting for a device interrupt: the IRQ handler
/// must never take this lock, and a preempted holder is still runnable, so a
/// waiter with interrupts enabled cannot deadlock the CPU.
pub struct SpinLock {
    locked: AtomicBool,
}

pub struct SpinGuard<'a> {
    lock: &'a SpinLock,
}

impl SpinLock {
    pub const fn new() -> Self {
        Self {
            locked: AtomicBool::new(false),
        }
    }

    pub fn lock(&self) -> SpinGuard<'_> {
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            unsafe { cpu::pause() };
        }
        SpinGuard { lock: self }
    }

    pub fn is_locked(&self) -> bool {
        self.locked.load(Ordering::Relaxed)
    }
}

impl Drop for SpinGuard<'_> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
    }
}

unsafe impl Sync for SpinLock {}
