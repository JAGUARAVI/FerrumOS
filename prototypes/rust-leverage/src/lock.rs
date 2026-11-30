//! A lock that owns the data it protects.
//!
//! FerrumOS currently has `IrqSpinLock` (data-less) plus 264 `static mut`
//! declarations; the association between a lock and the bytes it protects is
//! a comment and a review convention.  This type makes the association a
//! type: the only way to reach `T` is through `Guard<'_, T>`, and the guard
//! has the same lifetime as the borrow of the lock.
//!
//! This is the `kernel::sync::Mutex<T>` / `SpinLock<T>` pattern used by
//! Rust-for-Linux.  It is not a performance claim: the generated spin loop is
//! the same `compare_exchange_weak` + `pause` FerrumOS already uses.

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

/// A spin lock with interrupt-state bookkeeping left to the caller.
///
/// The kernel variant would disable interrupts in `lock` and restore them in
/// `Drop` (the existing `IrqGuard` does exactly that).  Keeping that detail
/// out of this host model keeps the prototype Miri-runnable.
pub struct Lock<T> {
    locked: AtomicBool,
    data: UnsafeCell<T>,
}

// SAFETY: `Lock` serialises all access to `T`; sending the lock to another
// thread is sound when `T` can be sent.  `T: Send` (not `Sync`) is the same
// bound `std::sync::Mutex` uses.
unsafe impl<T: Send> Send for Lock<T> {}
unsafe impl<T: Send> Sync for Lock<T> {}

pub struct Guard<'a, T> {
    lock: &'a Lock<T>,
}

impl<T> Lock<T> {
    pub const fn new(data: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            data: UnsafeCell::new(data),
        }
    }

    /// Acquire the lock, spinning with `pause`.
    pub fn lock(&self) -> Guard<'_, T> {
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        Guard { lock: self }
    }

    pub fn try_lock(&self) -> Option<Guard<'_, T>> {
        self.locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Guard { lock: self })
    }

    /// Mutable access without locking, available only through `&mut self`.
    /// This is the same escape hatch `std::sync::Mutex::get_mut` offers and is
    /// sound because the exclusive borrow proves no guard can exist.
    pub fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }

    pub fn into_inner(self) -> T {
        self.data.into_inner()
    }
}

impl<T> Deref for Guard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the guard holds the only permission to access `data`; the
        // shared borrow of the guard cannot outlive it.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for Guard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as above, and `&mut self` proves this guard is unique.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for Guard<'_, T> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn mutual_exclusion_and_visibility() {
        let lock = Arc::new(Lock::new(0u64));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let lock = Arc::clone(&lock);
            handles.push(thread::spawn(move || {
                for _ in 0..1_000 {
                    *lock.lock() += 1;
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(*lock.lock(), 4_000);
    }

    #[test]
    fn try_lock_is_nonblocking() {
        let lock = Lock::new(7u32);
        let guard = lock.lock();
        assert!(lock.try_lock().is_none());
        drop(guard);
        assert_eq!(*lock.try_lock().unwrap(), 7);
    }

    #[test]
    fn get_mut_needs_no_lock() {
        let mut lock = Lock::new(String::from("a"));
        lock.get_mut().push('b');
        assert_eq!(lock.into_inner(), "ab");
    }
}
