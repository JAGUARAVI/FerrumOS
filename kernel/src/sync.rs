//! Interrupt-safe spinlocks.
//!
//! Two shapes live here:
//!
//! * [`IrqSpinLock`]/[`SpinLock`] are *data-less*.  The bytes they protect are
//!   `static mut` globals, so the association between the lock and the data is
//!   a comment and a review convention.  They remain for the large, hot
//!   structures where a guard-owned rewrite is not yet done.
//! * [`IrqLock<T>`] *owns* its data in an `UnsafeCell`, and the only way to
//!   reach `T` is [`IrqLockGuard<T>`], whose lifetime is tied to the borrow of
//!   the lock.  Mutating the data without holding the lock is a compile error
//!   (outside this module), and `Send`/`Sync` follow the data, so a table that
//!   is not `Send` cannot silently become shareable.
//!
//! Both disable interrupts for the whole critical section and restore the
//! caller's `RFLAGS.IF` on guard drop, including on an early return.

use crate::cpu;
use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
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

// ---------------------------------------------------------------------------
// Lock that owns its data
// ---------------------------------------------------------------------------

/// An interrupt-safe spin lock that owns the data it protects.
///
/// `T` lives inside the lock, so there is no `static mut` to reach around the
/// guard: `lock()` is the only way to obtain `&T`/`&mut T`.  The guard restores
/// the caller's interrupt flag on drop, which is what makes the early-return
/// and `?` paths safe without a manual `restore_flags`.
///
/// Sized to the same two words as `IrqSpinLock` plus `T`; a table conversion
/// therefore does not add an allocation or an indirection.
pub struct IrqLock<T> {
    locked: AtomicBool,
    data: UnsafeCell<T>,
}

/// Exclusive access to the data owned by an [`IrqLock`].
///
/// The `'a` borrow ties the guard to the lock, so the data cannot outlive the
/// critical section and a second `lock()` on the same lock is a different
/// guard with its own borrow (the deadlock, if any, is the caller's).
pub struct IrqLockGuard<'a, T> {
    lock: &'a IrqLock<T>,
    flags: u64,
}

// SAFETY: `IrqLock` serialises every access to `T` with the same atomic
// protocol as `IrqSpinLock`.  `T: Send` (not `T: Sync`) is the bound
// `std::sync::Mutex` uses: a value may be moved between CPUs through the lock
// even when it has no shared-reference operations of its own.
unsafe impl<T: Send> Send for IrqLock<T> {}
unsafe impl<T: Send> Sync for IrqLock<T> {}

impl<T> IrqLock<T> {
    pub const fn new(data: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            data: UnsafeCell::new(data),
        }
    }

    /// Acquire the lock with interrupts disabled.  Spins with `pause`; an IRQ
    /// cannot preempt the holder because IRQs are off, so the wait is bounded
    /// by the other CPU's critical section.
    #[inline]
    pub fn lock(&self) -> IrqLockGuard<'_, T> {
        let flags = unsafe { cpu::save_and_disable() };
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            unsafe { cpu::pause() };
        }
        IrqLockGuard { lock: self, flags }
    }

    /// Non-blocking acquire.  Restores the interrupt flag before returning
    /// `None`, so a failed try is invisible to the caller.
    #[inline]
    pub fn try_lock(&self) -> Option<IrqLockGuard<'_, T>> {
        let flags = unsafe { cpu::save_and_disable() };
        match self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        {
            Ok(_) => Some(IrqLockGuard { lock: self, flags }),
            Err(_) => {
                unsafe { cpu::restore_flags(flags) };
                None
            }
        }
    }

    /// Mutable access without locking.  Sound because `&mut self` proves no
    /// guard can exist; used by `init` paths before the table is published.
    #[inline]
    pub fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }

    /// Consume the lock and return its data.
    #[inline]
    pub fn into_inner(self) -> T {
        self.data.into_inner()
    }

    #[inline]
    pub fn is_locked(&self) -> bool {
        self.locked.load(Ordering::Relaxed)
    }
}

impl<T> Deref for IrqLockGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: the guard holds the only permission to access `data`, and
        // the shared borrow cannot outlive it.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for IrqLockGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as above; `&mut self` proves this guard is unique.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for IrqLockGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
        // SAFETY: `flags` is exactly the value `save_and_disable` returned on
        // this CPU in `lock`/`try_lock`.
        unsafe { cpu::restore_flags(self.flags) };
    }
}
