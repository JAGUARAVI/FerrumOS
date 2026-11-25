//! Source-compatible no-op locks for single-threaded SDK programs.
//!
//! M1 has no thread API in the SDK (`SYS_THREAD_CREATE` exists in the kernel
//! but the SDK does not wrap it yet).  These types let code that will grow a
//! lock later compile today, without pretending to provide mutual exclusion
//! that this runtime cannot enforce.  Every type documents that.

use core::cell::{RefCell, UnsafeCell};

/// A lock that never blocks and is only correct while there is one thread.
pub struct Mutex<T> {
    value: UnsafeCell<T>,
}

// SAFETY: the SDK has no way to create a second thread; see the module docs.
unsafe impl<T: Send> Send for Mutex<T> {}
unsafe impl<T: Send> Sync for Mutex<T> {}

impl<T> Mutex<T> {
    pub const fn new(value: T) -> Self {
        Mutex { value: UnsafeCell::new(value) }
    }

    pub fn lock(&self) -> MutexGuard<'_, T> {
        MutexGuard { value: unsafe { &mut *self.value.get() } }
    }
}

pub struct MutexGuard<'a, T> {
    value: &'a mut T,
}

impl<T> core::ops::Deref for MutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.value
    }
}

impl<T> core::ops::DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.value
    }
}

/// Single-threaded `RefCell` alias.
pub type ThreadLocalCell<T> = RefCell<T>;
