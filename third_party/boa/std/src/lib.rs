//! Minimal `std` compatibility layer for FerrumOS.
//!
//! This crate is deliberately *named* `std`: for `x86_64-unknown-none` there
//! is no sysroot `std`, and Cargo passes this rlib as `--extern std=...`.
//! Crates that were written with `std` in scope (Boa and friends) then get:
//!   * `core`/`alloc` re-exports for the portable surface,
//!   * `hashbrown`/`alloc` collections,
//!   * a single-threaded `thread_local!`,
//!   * a PIT/uptime clock hook,
//!   * `fmt::Write` based printing hooks,
//!   * a `FloatExt` trait in the prelude supplying the `f64` methods that
//!     live in std only (`sqrt`, `sin`, `floor`, ...), backed by `libm`.
//!
//! It is NOT a general std implementation; it implements exactly the surface
//! Boa needs on a single-core `no_std` target.

#![no_std]
#![allow(clippy::missing_safety_doc)]

extern crate alloc as alloc_crate;

pub mod alloc {
    //! Allocator interface (subset of `std::alloc`).
    pub use alloc_crate::alloc::*;
}

// ---------------------------------------------------------------------------
// core re-exports
// ---------------------------------------------------------------------------
pub use core::{
    any, array, ascii, cell, char, clone, cmp, convert, error, f32, f64, ffi, fmt, hash,
    hint, iter, marker, mem, num, ops, option, panic, ptr, result, slice, str, task,
    future, pin, time as core_time,
};
pub use core::unreachable;
pub mod borrow {
    pub use core::borrow::*;
    pub use alloc_crate::borrow::{Cow, ToOwned};
}
pub use core::primitive::{bool, i128, i16, i32, i64, i8, isize, u128, u16, u32, u64, u8, usize};

// ---------------------------------------------------------------------------
// alloc re-exports
// ---------------------------------------------------------------------------
pub use alloc_crate::{
    borrow::{Cow, ToOwned},
    boxed::{self, Box},
    format,
    rc::{self, Rc, Weak},
    string::{self, String, ToString},
    sync::{Arc, Weak as ArcWeak},
    vec::{self, Vec},
};

// ---------------------------------------------------------------------------
// collections
// ---------------------------------------------------------------------------
pub mod collections {
    pub use alloc_crate::collections::{
        BTreeMap, BTreeSet, BinaryHeap, LinkedList, VecDeque, btree_map, btree_set,
    };
    pub use hashbrown::{HashMap, HashSet};

    pub mod hash_map {
        pub use hashbrown::hash_map::{
            Drain, Entry, IntoIter, Iter, IntoKeys, IntoValues, Keys, OccupiedEntry, VacantEntry,
            Values, ValuesMut,
        };
        pub use super::{DefaultHasher, RandomState};
    }

    pub mod hash_set {
        pub use hashbrown::hash_set::{
            Difference, Drain, Entry, Intersection, IntoIter, Iter, SymmetricDifference, Union,
        };
        pub use super::{DefaultHasher, RandomState};
    }

    /// Deterministic replacement for `std::collections::hash_map::RandomState`.
    /// Boa uses it for shape/flowgraph maps where the exact hash values are
    /// irrelevant; determinism is preferable for reproducible serial output.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct RandomState;

    impl RandomState {
        pub const fn new() -> Self {
            RandomState
        }
    }

    impl core::hash::BuildHasher for RandomState {
        type Hasher = DefaultHasher;
        fn build_hasher(&self) -> DefaultHasher {
            DefaultHasher::new()
        }
    }

    /// FNV-1a based `DefaultHasher` (deterministic).
    #[derive(Clone, Debug)]
    pub struct DefaultHasher(u64);

    impl DefaultHasher {
        pub const fn new() -> Self {
            DefaultHasher(0xcbf2_9ce4_8422_2325)
        }
    }

    impl core::hash::Hasher for DefaultHasher {
        fn finish(&self) -> u64 {
            self.0
        }
        fn write(&mut self, bytes: &[u8]) {
            for b in bytes {
                self.0 ^= u64::from(*b);
                self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// sync (single core, no blocking primitives needed by the engine)
// ---------------------------------------------------------------------------
pub mod sync {
    pub mod atomic {
        pub use core::sync::atomic::*;
    }

    pub use core::sync::atomic::Ordering;
    pub use alloc_crate::sync::Arc;

    /// Single-threaded `LazyLock` (subset of std's API).
    pub struct LazyLock<T> {
        once: core::sync::atomic::AtomicU8,
        init: core::cell::UnsafeCell<Option<fn() -> T>>,
        value: core::cell::UnsafeCell<core::mem::MaybeUninit<T>>,
    }

    unsafe impl<T> Sync for LazyLock<T> {}

    impl<T> LazyLock<T> {
        pub const fn new(init: fn() -> T) -> Self {
            LazyLock {
                once: core::sync::atomic::AtomicU8::new(0),
                init: core::cell::UnsafeCell::new(Some(init)),
                value: core::cell::UnsafeCell::new(core::mem::MaybeUninit::uninit()),
            }
        }
    }

    impl<T> core::ops::Deref for LazyLock<T> {
        type Target = T;
        fn deref(&self) -> &T {
            use core::sync::atomic::Ordering;
            if self.once.load(Ordering::Acquire) != 2 {
                // SAFETY: single-threaded initialisation.
                unsafe {
                    let f = (*self.init.get()).take().expect("LazyLock init");
                    (*self.value.get()).write(f());
                }
                self.once.store(2, Ordering::Release);
            }
            // SAFETY: initialised above.
            unsafe { (*self.value.get()).assume_init_ref() }
        }
    }

    /// Minimal spin mutex. Only used by code paths that never contend on a
    /// single-BSP OS (Boa's shared array buffer futex is compiled but unused).
    pub struct Mutex<T: ?Sized> {
        locked: core::sync::atomic::AtomicBool,
        value: core::cell::UnsafeCell<T>,
    }

    unsafe impl<T: ?Sized + Send> Sync for Mutex<T> {}
    unsafe impl<T: ?Sized + Send> Send for Mutex<T> {}

    pub struct MutexGuard<'a, T: ?Sized> {
        lock: &'a Mutex<T>,
    }

    impl<T> Mutex<T> {
        pub const fn new(value: T) -> Self {
            Mutex {
                locked: core::sync::atomic::AtomicBool::new(false),
                value: core::cell::UnsafeCell::new(value),
            }
        }
    }

    impl<T: ?Sized> Mutex<T> {
        pub fn lock(&self) -> MutexGuard<'_, T> {
            while self
                .locked
                .compare_exchange_weak(
                    false,
                    true,
                    Ordering::Acquire,
                    Ordering::Relaxed,
                )
                .is_err()
            {
                core::hint::spin_loop();
            }
            MutexGuard { lock: self }
        }
        pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
            if self
                .locked
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                Some(MutexGuard { lock: self })
            } else {
                None
            }
        }
        pub fn get_mut(&mut self) -> &mut T {
            // SAFETY: `&mut self` guarantees exclusive access.
            unsafe { &mut *self.value.get() }
        }
    }

    impl<'a, T: ?Sized> core::ops::Deref for MutexGuard<'a, T> {
        type Target = T;
        fn deref(&self) -> &T {
            // SAFETY: the guard holds the spin lock.
            unsafe { &*self.lock.value.get() }
        }
    }

    impl<'a, T: ?Sized> core::ops::DerefMut for MutexGuard<'a, T> {
        fn deref_mut(&mut self) -> &mut T {
            // SAFETY: the guard holds the spin lock.
            unsafe { &mut *self.lock.value.get() }
        }
    }

    impl<'a, T: ?Sized> Drop for MutexGuard<'a, T> {
        fn drop(&mut self) {
            self.lock.locked.store(false, Ordering::Release);
        }
    }

    /// No blocking on FerrumOS: a wake simply does nothing and wait returns
    /// immediately (the engine's futex builtins are compiled but not exposed).
    pub struct Condvar;

    impl Condvar {
        pub const fn new() -> Self {
            Condvar
        }
        pub fn wait<'a, T>(&self, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
            guard
        }
        pub fn notify_one(&self) {}
        pub fn notify_all(&self) {}
    }

    impl Default for Condvar {
        fn default() -> Self {
            Self::new()
        }
    }
}

// ---------------------------------------------------------------------------
// thread_local! (single-threaded lazy statics)
// ---------------------------------------------------------------------------
pub struct LocalKey<T: 'static> {
    init: fn() -> T,
    state: core::sync::atomic::AtomicU8,
    value: core::cell::UnsafeCell<core::mem::MaybeUninit<T>>,
}

unsafe impl<T: 'static> Sync for LocalKey<T> {}

impl<T: 'static> LocalKey<T> {
    pub const fn new(init: fn() -> T) -> Self {
        LocalKey {
            init,
            state: core::sync::atomic::AtomicU8::new(0),
            value: core::cell::UnsafeCell::new(core::mem::MaybeUninit::uninit()),
        }
    }

    #[inline]
    pub fn with<R>(&'static self, f: impl FnOnce(&T) -> R) -> R {
        use core::sync::atomic::Ordering;
        if self.state.load(Ordering::Acquire) != 2 {
            // Single BSP: no concurrent initialisation possible.
            if self.state.load(Ordering::Relaxed) == 0 {
                self.state.store(1, Ordering::Relaxed);
                // SAFETY: unique initialisation on the only thread.
                unsafe {
                    (*self.value.get()).write((self.init)());
                }
                self.state.store(2, Ordering::Release);
            } else {
                panic!("thread_local re-entrant initialization");
            }
        }
        // SAFETY: initialised above, never moved out, single thread.
        let v = unsafe { (*self.value.get()).assume_init_ref() };
        f(v)
    }

    pub fn try_with<R>(&'static self, f: impl FnOnce(&T) -> R) -> Result<R, AccessError> {
        Ok(self.with(f))
    }
}

impl<T: 'static + Copy> LocalKey<core::cell::Cell<T>> {
    pub fn get(&'static self) -> T {
        self.with(core::cell::Cell::get)
    }
    pub fn set(&'static self, value: T) {
        self.with(|cell| cell.set(value));
    }
}

#[derive(Debug)]
pub struct AccessError;

impl fmt::Display for AccessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("cannot access a Thread Local Storage value")
    }
}

#[macro_export]
macro_rules! __thread_local_one {
    ($(#[$attr:meta])* $vis:vis static $name:ident: $t:ty = const { $init:expr };) => {
        $(#[$attr])* $vis static $name: $crate::LocalKey<$t> =
            $crate::LocalKey::new(|| $init);
    };
    ($(#[$attr:meta])* $vis:vis static $name:ident: $t:ty = $init:expr;) => {
        $(#[$attr])* $vis static $name: $crate::LocalKey<$t> =
            $crate::LocalKey::new(|| $init);
    };
}

#[macro_export]
macro_rules! thread_local {
    ($(#[$attr:meta])* $vis:vis static $name:ident: $t:ty = const { $init:expr } $(;)?) => {
        $crate::__thread_local_one!($(#[$attr])* $vis static $name: $t = const { $init };);
    };
    ($(#[$attr:meta])* $vis:vis static $name:ident: $t:ty = $init:expr $(;)?) => {
        $crate::__thread_local_one!($(#[$attr])* $vis static $name: $t = $init;);
    };
    ($(#[$attr:meta])* $vis:vis static $name:ident: $t:ty = const { $init:expr }; $($rest:tt)+) => {
        $crate::__thread_local_one!($(#[$attr])* $vis static $name: $t = const { $init };);
        $crate::thread_local!($($rest)+);
    };
    ($(#[$attr:meta])* $vis:vis static $name:ident: $t:ty = $init:expr; $($rest:tt)+) => {
        $crate::__thread_local_one!($(#[$attr])* $vis static $name: $t = $init;);
        $crate::thread_local!($($rest)+);
    };
}

// ---------------------------------------------------------------------------
// time
// ---------------------------------------------------------------------------
pub mod time {
    use core::fmt;
    use core::ops::{Add, AddAssign, Sub, SubAssign};

    /// Platform hook: monotonic nanoseconds since boot. Default 0.
    pub fn now_nanos() -> u64 {
        crate::platform::now_nanos()
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct Duration {
        secs: u64,
        nanos: u32,
    }

    impl Duration {
        pub const ZERO: Duration = Duration::new(0, 0);
        pub const MAX: Duration = Duration::new(u64::MAX, 999_999_999);

        pub const fn new(secs: u64, nanos: u32) -> Duration {
            Duration {
                secs: secs + (nanos / 1_000_000_000) as u64,
                nanos: nanos % 1_000_000_000,
            }
        }
        pub const fn from_secs(secs: u64) -> Duration {
            Duration { secs, nanos: 0 }
        }
        pub const fn from_millis(millis: u64) -> Duration {
            Duration::new(millis / 1000, ((millis % 1000) * 1_000_000) as u32)
        }
        pub const fn from_micros(micros: u64) -> Duration {
            Duration::new(micros / 1_000_000, ((micros % 1_000_000) * 1000) as u32)
        }
        pub const fn from_nanos(nanos: u64) -> Duration {
            Duration::new(nanos / 1_000_000_000, (nanos % 1_000_000_000) as u32)
        }
        pub fn from_secs_f64(secs: f64) -> Duration {
            if !(secs >= 0.0) || secs > u64::MAX as f64 {
                return Duration::ZERO;
            }
            let whole = secs as u64;
            let frac = secs - whole as f64;
            Duration {
                secs: whole,
                nanos: (frac * 1e9) as u32,
            }
        }
        pub const fn as_secs(&self) -> u64 {
            self.secs
        }
        pub const fn subsec_nanos(&self) -> u32 {
            self.nanos
        }
        pub const fn as_millis(&self) -> u128 {
            (self.secs as u128) * 1000 + (self.nanos / 1_000_000) as u128
        }
        pub const fn as_micros(&self) -> u128 {
            (self.secs as u128) * 1_000_000 + (self.nanos / 1000) as u128
        }
        pub const fn as_nanos(&self) -> u128 {
            (self.secs as u128) * 1_000_000_000 + self.nanos as u128
        }
        pub const fn as_secs_f64(&self) -> f64 {
            self.secs as f64 + self.nanos as f64 / 1e9
        }
        pub const fn is_zero(&self) -> bool {
            self.secs == 0 && self.nanos == 0
        }
        pub fn checked_add(self, rhs: Duration) -> Option<Duration> {
            let secs = self.secs.checked_add(rhs.secs)?;
            let nanos = self.nanos + rhs.nanos;
            if nanos >= 1_000_000_000 {
                Some(Duration {
                    secs: secs.checked_add(1)?,
                    nanos: nanos - 1_000_000_000,
                })
            } else {
                Some(Duration { secs, nanos })
            }
        }
        pub fn checked_sub(self, rhs: Duration) -> Option<Duration> {
            if self < rhs {
                return None;
            }
            if self.nanos >= rhs.nanos {
                Some(Duration {
                    secs: self.secs - rhs.secs,
                    nanos: self.nanos - rhs.nanos,
                })
            } else {
                Some(Duration {
                    secs: self.secs - rhs.secs - 1,
                    nanos: self.nanos + 1_000_000_000 - rhs.nanos,
                })
            }
        }
        pub fn saturating_sub(self, rhs: Duration) -> Duration {
            self.checked_sub(rhs).unwrap_or(Duration::ZERO)
        }
        pub fn as_secs_f32(&self) -> f32 {
            self.as_secs_f64() as f32
        }
    }

    impl Add for Duration {
        type Output = Duration;
        fn add(self, rhs: Duration) -> Duration {
            self.checked_add(rhs).unwrap_or(Duration::MAX)
        }
    }
    impl AddAssign for Duration {
        fn add_assign(&mut self, rhs: Duration) {
            *self = *self + rhs;
        }
    }
    impl Sub for Duration {
        type Output = Duration;
        fn sub(self, rhs: Duration) -> Duration {
            self.checked_sub(rhs).unwrap_or(Duration::ZERO)
        }
    }
    impl SubAssign for Duration {
        fn sub_assign(&mut self, rhs: Duration) {
            *self = *self - rhs;
        }
    }
    impl fmt::Display for Duration {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{}.{:09}s", self.secs, self.nanos)
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct Instant(u64);

    impl Instant {
        pub fn now() -> Instant {
            Instant(now_nanos())
        }
        pub const fn from_nanos(n: u64) -> Instant {
            Instant(n)
        }
        pub fn duration_since(&self, earlier: Instant) -> Duration {
            Duration::from_nanos(self.0.saturating_sub(earlier.0))
        }
        pub fn checked_duration_since(&self, earlier: Instant) -> Option<Duration> {
            self.0.checked_sub(earlier.0).map(Duration::from_nanos)
        }
        pub fn saturating_duration_since(&self, earlier: Instant) -> Duration {
            Duration::from_nanos(self.0.saturating_sub(earlier.0))
        }
        pub fn elapsed(&self) -> Duration {
            Instant::now().duration_since(*self)
        }
        pub fn checked_add(&self, d: Duration) -> Option<Instant> {
            self.0.checked_add(d.as_nanos() as u64).map(Instant)
        }
        pub fn checked_sub(&self, d: Duration) -> Option<Instant> {
            self.0.checked_sub(d.as_nanos() as u64).map(Instant)
        }
    }

    impl Add<Duration> for Instant {
        type Output = Instant;
        fn add(self, d: Duration) -> Instant {
            Instant(self.0.saturating_add(d.as_nanos() as u64))
        }
    }
    impl AddAssign<Duration> for Instant {
        fn add_assign(&mut self, d: Duration) {
            *self = *self + d;
        }
    }
    impl Sub<Duration> for Instant {
        type Output = Instant;
        fn sub(self, d: Duration) -> Instant {
            Instant(self.0.saturating_sub(d.as_nanos() as u64))
        }
    }
    impl Sub<Instant> for Instant {
        type Output = Duration;
        fn sub(self, earlier: Instant) -> Duration {
            self.duration_since(earlier)
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct SystemTime(u64);

    pub const UNIX_EPOCH: SystemTime = SystemTime(0);

    impl SystemTime {
        pub fn now() -> SystemTime {
            SystemTime(crate::platform::epoch_nanos())
        }
        pub fn duration_since(&self, earlier: SystemTime) -> Result<Duration, SystemTimeError> {
            if self.0 >= earlier.0 {
                Ok(Duration::from_nanos(self.0 - earlier.0))
            } else {
                Err(SystemTimeError(Duration::from_nanos(earlier.0 - self.0)))
            }
        }
        pub fn elapsed(&self) -> Result<Duration, SystemTimeError> {
            SystemTime::now().duration_since(*self)
        }
        pub fn checked_add(&self, d: Duration) -> Option<SystemTime> {
            self.0.checked_add(d.as_nanos() as u64).map(SystemTime)
        }
        pub fn checked_sub(&self, d: Duration) -> Option<SystemTime> {
            self.0.checked_sub(d.as_nanos() as u64).map(SystemTime)
        }
    }

    impl Add<Duration> for SystemTime {
        type Output = SystemTime;
        fn add(self, d: Duration) -> SystemTime {
            SystemTime(self.0.saturating_add(d.as_nanos() as u64))
        }
    }
    impl Sub<Duration> for SystemTime {
        type Output = SystemTime;
        fn sub(self, d: Duration) -> SystemTime {
            SystemTime(self.0.saturating_sub(d.as_nanos() as u64))
        }
    }
    impl Sub<SystemTime> for SystemTime {
        type Output = Duration;
        fn sub(self, earlier: SystemTime) -> Duration {
            Duration::from_nanos(self.0.saturating_sub(earlier.0))
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct SystemTimeError(pub Duration);

    impl fmt::Display for SystemTimeError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("second time provided was later than self")
        }
    }
}

// ---------------------------------------------------------------------------
// float methods that std supplies via libm
// ---------------------------------------------------------------------------
pub mod math {
    pub trait FloatExt {
        fn acos(self) -> Self;
        fn acosh(self) -> Self;
        fn asin(self) -> Self;
        fn asinh(self) -> Self;
        fn atan(self) -> Self;
        fn atanh(self) -> Self;
        fn atan2(self, other: Self) -> Self;
        fn cbrt(self) -> Self;
        fn ceil(self) -> Self;
        fn cos(self) -> Self;
        fn cosh(self) -> Self;
        fn exp(self) -> Self;
        fn exp_m1(self) -> Self;
        fn expm1(self) -> Self;
        fn floor(self) -> Self;
        fn fract(self) -> Self;
        fn hypot(self, other: Self) -> Self;
        fn ln(self) -> Self;
        fn ln_1p(self) -> Self;
        fn log(self, base: Self) -> Self;
        fn log2(self) -> Self;
        fn log10(self) -> Self;
        fn mul_add(self, a: Self, b: Self) -> Self;
        fn powf(self, n: Self) -> Self;
        fn powi(self, n: i32) -> Self;
        fn round(self) -> Self;
        fn round_ties_even(self) -> Self;
        fn sin(self) -> Self;
        fn sinh(self) -> Self;
        fn sqrt(self) -> Self;
        fn tan(self) -> Self;
        fn tanh(self) -> Self;
        fn trunc(self) -> Self;
        fn to_degrees(self) -> Self;
        fn to_radians(self) -> Self;
        fn rem_euclid(self, rhs: Self) -> Self;
    }

    impl FloatExt for f64 {
        #[inline]
        fn acos(self) -> Self {
            libm::acos(self)
        }
        #[inline]
        fn acosh(self) -> Self {
            libm::acosh(self)
        }
        #[inline]
        fn asin(self) -> Self {
            libm::asin(self)
        }
        #[inline]
        fn asinh(self) -> Self {
            libm::asinh(self)
        }
        #[inline]
        fn atan(self) -> Self {
            libm::atan(self)
        }
        #[inline]
        fn atanh(self) -> Self {
            libm::atanh(self)
        }
        #[inline]
        fn atan2(self, other: Self) -> Self {
            libm::atan2(self, other)
        }
        #[inline]
        fn cbrt(self) -> Self {
            libm::cbrt(self)
        }
        #[inline]
        fn ceil(self) -> Self {
            libm::ceil(self)
        }
        #[inline]
        fn cos(self) -> Self {
            libm::cos(self)
        }
        #[inline]
        fn cosh(self) -> Self {
            libm::cosh(self)
        }
        #[inline]
        fn exp(self) -> Self {
            libm::exp(self)
        }
        #[inline]
        fn exp_m1(self) -> Self {
            libm::expm1(self)
        }
        #[inline]
        fn expm1(self) -> Self {
            libm::expm1(self)
        }
        #[inline]
        fn floor(self) -> Self {
            libm::floor(self)
        }
        #[inline]
        fn fract(self) -> Self {
            self - libm::trunc(self)
        }
        #[inline]
        fn hypot(self, other: Self) -> Self {
            libm::hypot(self, other)
        }
        #[inline]
        fn ln(self) -> Self {
            libm::log(self)
        }
        #[inline]
        fn ln_1p(self) -> Self {
            libm::log1p(self)
        }
        #[inline]
        fn log(self, base: Self) -> Self {
            libm::log(self) / libm::log(base)
        }
        #[inline]
        fn log2(self) -> Self {
            libm::log2(self)
        }
        #[inline]
        fn log10(self) -> Self {
            libm::log10(self)
        }
        #[inline]
        fn mul_add(self, a: Self, b: Self) -> Self {
            libm::fma(self, a, b)
        }
        #[inline]
        fn powf(self, n: Self) -> Self {
            libm::pow(self, n)
        }
        #[inline]
        fn powi(self, n: i32) -> Self {
            libm::pow(self, n as f64)
        }
        #[inline]
        fn round(self) -> Self {
            libm::round(self)
        }
        #[inline]
        fn round_ties_even(self) -> Self {
            libm::rint(self)
        }
        #[inline]
        fn sin(self) -> Self {
            libm::sin(self)
        }
        #[inline]
        fn sinh(self) -> Self {
            libm::sinh(self)
        }
        #[inline]
        fn sqrt(self) -> Self {
            libm::sqrt(self)
        }
        #[inline]
        fn tan(self) -> Self {
            libm::tan(self)
        }
        #[inline]
        fn tanh(self) -> Self {
            libm::tanh(self)
        }
        #[inline]
        fn trunc(self) -> Self {
            libm::trunc(self)
        }
        #[inline]
        fn to_degrees(self) -> Self {
            self * (180.0 / core::f64::consts::PI)
        }
        #[inline]
        fn to_radians(self) -> Self {
            self * (core::f64::consts::PI / 180.0)
        }
        #[inline]
        fn rem_euclid(self, rhs: Self) -> Self {
            let r = libm::fmod(self, rhs);
            if r < 0.0 {
                r + libm::fabs(rhs)
            } else {
                r
            }
        }
    }

    impl FloatExt for f32 {
        #[inline]
        fn acos(self) -> Self {
            libm::acosf(self)
        }
        #[inline]
        fn acosh(self) -> Self {
            libm::acoshf(self)
        }
        #[inline]
        fn asin(self) -> Self {
            libm::asinf(self)
        }
        #[inline]
        fn asinh(self) -> Self {
            libm::asinhf(self)
        }
        #[inline]
        fn atan(self) -> Self {
            libm::atanf(self)
        }
        #[inline]
        fn atanh(self) -> Self {
            libm::atanhf(self)
        }
        #[inline]
        fn atan2(self, other: Self) -> Self {
            libm::atan2f(self, other)
        }
        #[inline]
        fn cbrt(self) -> Self {
            libm::cbrtf(self)
        }
        #[inline]
        fn ceil(self) -> Self {
            libm::ceilf(self)
        }
        #[inline]
        fn cos(self) -> Self {
            libm::cosf(self)
        }
        #[inline]
        fn cosh(self) -> Self {
            libm::coshf(self)
        }
        #[inline]
        fn exp(self) -> Self {
            libm::expf(self)
        }
        #[inline]
        fn exp_m1(self) -> Self {
            libm::expm1f(self)
        }
        #[inline]
        fn expm1(self) -> Self {
            libm::expm1f(self)
        }
        #[inline]
        fn floor(self) -> Self {
            libm::floorf(self)
        }
        #[inline]
        fn fract(self) -> Self {
            self - libm::truncf(self)
        }
        #[inline]
        fn hypot(self, other: Self) -> Self {
            libm::hypotf(self, other)
        }
        #[inline]
        fn ln(self) -> Self {
            libm::logf(self)
        }
        #[inline]
        fn ln_1p(self) -> Self {
            libm::log1pf(self)
        }
        #[inline]
        fn log(self, base: Self) -> Self {
            libm::logf(self) / libm::logf(base)
        }
        #[inline]
        fn log2(self) -> Self {
            libm::log2f(self)
        }
        #[inline]
        fn log10(self) -> Self {
            libm::log10f(self)
        }
        #[inline]
        fn mul_add(self, a: Self, b: Self) -> Self {
            libm::fmaf(self, a, b)
        }
        #[inline]
        fn powf(self, n: Self) -> Self {
            libm::powf(self, n)
        }
        #[inline]
        fn powi(self, n: i32) -> Self {
            libm::powf(self, n as f32)
        }
        #[inline]
        fn round(self) -> Self {
            libm::roundf(self)
        }
        #[inline]
        fn round_ties_even(self) -> Self {
            libm::rintf(self)
        }
        #[inline]
        fn sin(self) -> Self {
            libm::sinf(self)
        }
        #[inline]
        fn sinh(self) -> Self {
            libm::sinhf(self)
        }
        #[inline]
        fn sqrt(self) -> Self {
            libm::sqrtf(self)
        }
        #[inline]
        fn tan(self) -> Self {
            libm::tanf(self)
        }
        #[inline]
        fn tanh(self) -> Self {
            libm::tanhf(self)
        }
        #[inline]
        fn trunc(self) -> Self {
            libm::truncf(self)
        }
        #[inline]
        fn to_degrees(self) -> Self {
            self * (180.0 / core::f32::consts::PI)
        }
        #[inline]
        fn to_radians(self) -> Self {
            self * (core::f32::consts::PI / 180.0)
        }
        #[inline]
        fn rem_euclid(self, rhs: Self) -> Self {
            let r = libm::fmodf(self, rhs);
            if r < 0.0 {
                r + libm::fabsf(rhs)
            } else {
                r
            }
        }
    }
}

// ---------------------------------------------------------------------------
// io / printing
// ---------------------------------------------------------------------------
pub mod io {
    use crate::fmt;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ErrorKind {
        NotFound,
        PermissionDenied,
        InvalidInput,
        UnexpectedEof,
        Other,
        Unsupported,
    }

    #[derive(Clone, Debug)]
    pub struct Error {
        kind: ErrorKind,
        msg: alloc_crate::string::String,
    }

    impl Error {
        pub fn new(kind: ErrorKind, msg: impl Into<alloc_crate::string::String>) -> Self {
            Error { kind, msg: msg.into() }
        }
        pub fn kind(&self) -> ErrorKind {
            self.kind
        }
        pub fn other(msg: &'static str) -> Self {
            Error::new(ErrorKind::Other, msg)
        }
    }

    impl fmt::Display for Error {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(&self.msg)
        }
    }

    impl core::error::Error for Error {}

    pub type Result<T> = core::result::Result<T, Error>;

    pub trait Write {
        fn write(&mut self, buf: &[u8]) -> Result<usize>;
        fn flush(&mut self) -> Result<()>;
        fn write_all(&mut self, mut buf: &[u8]) -> Result<()> {
            while !buf.is_empty() {
                match self.write(buf) {
                    Ok(0) => return Err(Error::other("write zero")),
                    Ok(n) => buf = &buf[n..],
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
        fn write_fmt(&mut self, args: fmt::Arguments<'_>) -> Result<()> {
            struct Adapter<'a, T: ?Sized>(&'a mut T);
            impl<T: Write + ?Sized> fmt::Write for Adapter<'_, T> {
                fn write_str(&mut self, s: &str) -> fmt::Result {
                    self.0.write_all(s.as_bytes()).map_err(|_| fmt::Error)
                }
            }
            fmt::write(&mut Adapter(self), args).map_err(|_| Error::other("fmt"))
        }
    }

    pub trait Read {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize>;
        fn read_exact(&mut self, mut buf: &mut [u8]) -> Result<()> {
            while !buf.is_empty() {
                match self.read(buf) {
                    Ok(0) => return Err(Error::new(ErrorKind::UnexpectedEof, "eof")),
                    Ok(n) => {
                        buf = &mut buf[n..];
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
        fn bytes(self) -> Bytes<Self>
        where
            Self: Sized,
        {
            Bytes { inner: self }
        }
    }

    impl<R: Read + ?Sized> Read for &mut R {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
            (**self).read(buf)
        }
    }

    impl Read for &[u8] {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
            let n = core::cmp::min(buf.len(), self.len());
            buf[..n].copy_from_slice(&self[..n]);
            *self = &self[n..];
            Ok(n)
        }
    }

    impl Read for alloc_crate::vec::Vec<u8> {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
            let n = core::cmp::min(buf.len(), self.len());
            buf[..n].copy_from_slice(&self[..n]);
            self.drain(..n);
            Ok(n)
        }
    }

    #[derive(Debug)]
    pub struct Bytes<R> {
        inner: R,
    }

    impl<R: Read> Iterator for Bytes<R> {
        type Item = Result<u8>;
        fn next(&mut self) -> Option<Result<u8>> {
            let mut b = [0u8; 1];
            match self.inner.read(&mut b) {
                Ok(0) => None,
                Ok(_) => Some(Ok(b[0])),
                Err(e) => Some(Err(e)),
            }
        }
    }

    #[derive(Debug)]
    pub struct BufReader<R> {
        inner: R,
    }

    impl<R: Read> BufReader<R> {
        pub fn new(inner: R) -> Self {
            BufReader { inner }
        }
        pub fn into_inner(self) -> R {
            self.inner
        }
        pub fn get_ref(&self) -> &R {
            &self.inner
        }
        pub fn get_mut(&mut self) -> &mut R {
            &mut self.inner
        }
    }

    impl<R: Read> Read for BufReader<R> {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
            self.inner.read(buf)
        }
    }

    pub struct File;

    impl File {
        pub fn open(_p: impl AsRef<crate::path::Path>) -> Result<File> {
            Err(Error::new(ErrorKind::NotFound, "no filesystem"))
        }
    }

    impl Read for File {
        fn read(&mut self, _buf: &mut [u8]) -> Result<usize> {
            Err(Error::new(ErrorKind::NotFound, "no filesystem"))
        }
    }

    pub struct Cursor<T> {
        inner: T,
        pos: usize,
    }

    impl<T> Cursor<T> {
        pub const fn new(inner: T) -> Self {
            Cursor { inner, pos: 0 }
        }
        pub fn into_inner(self) -> T {
            self.inner
        }
        pub fn position(&self) -> u64 {
            self.pos as u64
        }
        pub fn set_position(&mut self, pos: u64) {
            self.pos = pos as usize;
        }
        pub fn get_ref(&self) -> &T {
            &self.inner
        }
        pub fn get_mut(&mut self) -> &mut T {
            &mut self.inner
        }
    }

    impl<T: AsRef<[u8]>> Read for Cursor<T> {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
            let data = self.inner.as_ref();
            let n = core::cmp::min(buf.len(), data.len().saturating_sub(self.pos));
            buf[..n].copy_from_slice(&data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    impl Write for alloc_crate::vec::Vec<u8> {
        fn write(&mut self, buf: &[u8]) -> Result<usize> {
            self.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> Result<()> {
            Ok(())
        }
    }

    pub struct Stdout;
    pub struct Stderr;
    pub struct Stdin;

    impl Write for Stdout {
        fn write(&mut self, buf: &[u8]) -> Result<usize> {
            crate::platform::write(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> Result<()> {
            Ok(())
        }
    }
    impl Write for Stderr {
        fn write(&mut self, buf: &[u8]) -> Result<usize> {
            crate::platform::write(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> Result<()> {
            Ok(())
        }
    }
    impl Read for Stdin {
        fn read(&mut self, _buf: &mut [u8]) -> Result<usize> {
            Ok(0)
        }
    }

    pub fn stdout() -> Stdout {
        Stdout
    }
    pub fn stderr() -> Stderr {
        Stderr
    }
    pub fn stdin() -> Stdin {
        Stdin
    }

    pub fn _print(args: fmt::Arguments<'_>) {
        let mut out = Stdout;
        let _ = out.write_fmt(args);
    }
    pub fn _eprint(args: fmt::Arguments<'_>) {
        let mut out = Stderr;
        let _ = out.write_fmt(args);
    }
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => { $crate::io::_print(core::format_args!($($arg)*)) };
}
#[macro_export]
macro_rules! println {
    () => { $crate::print!("\n") };
    ($($arg:tt)*) => { $crate::io::_print(core::format_args!("{}\n", core::format_args!($($arg)*))) };
}
#[macro_export]
macro_rules! eprintln {
    () => { $crate::io::_eprint(core::format_args!("\n")) };
    ($($arg:tt)*) => { $crate::io::_eprint(core::format_args!("{}\n", core::format_args!($($arg)*))) };
}
#[macro_export]
macro_rules! dbg {
    ($($arg:tt)*) => { $crate::eprintln!("[dbg] {}", core::format_args!($($arg)*)) };
}

// ---------------------------------------------------------------------------
// thread / process stubs
// ---------------------------------------------------------------------------
pub mod thread {
    pub fn panicking() -> bool {
        false
    }
    pub fn sleep(_d: crate::time::Duration) {
        // Single-threaded cooperative runtime: yielding is done by the host.
    }
    pub fn yield_now() {}
    pub fn spawn<F: FnOnce() + 'static>(_f: F) {}
    pub fn current() -> Thread {
        Thread
    }
    pub struct Thread;
    impl Thread {
        pub fn id(&self) -> ThreadId {
            ThreadId(1)
        }
    }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct ThreadId(u64);
}

pub mod process {
    pub fn abort() -> ! {
        crate::platform::abort()
    }
    pub fn exit(code: i32) -> ! {
        crate::platform::exit(code)
    }
}

// ---------------------------------------------------------------------------
// path stubs (module file loading is disabled on FerrumOS)
// ---------------------------------------------------------------------------
pub mod path {
    use alloc_crate::string::String;
    use alloc_crate::vec::Vec;

    #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
    pub struct PathBuf(String);

    impl PathBuf {
        pub fn new() -> Self {
            PathBuf(String::new())
        }
        pub fn push(&mut self, p: impl AsRef<str>) {
            if !self.0.is_empty() && !self.0.ends_with('/') {
                self.0.push('/');
            }
            self.0.push_str(p.as_ref());
        }
        pub fn pop(&mut self) -> bool {
            if let Some(i) = self.0.rfind('/') {
                self.0.truncate(i);
                true
            } else if !self.0.is_empty() {
                self.0.clear();
                true
            } else {
                false
            }
        }
        pub fn as_path(&self) -> &Path {
            Path::new(&self.0)
        }
        pub fn to_str(&self) -> Option<&str> {
            Some(&self.0)
        }
        pub fn join(&self, p: impl AsRef<Path>) -> PathBuf {
            let mut b = self.clone();
            b.push(p.as_ref().as_str());
            b
        }
        pub fn starts_with(&self, base: impl AsRef<Path>) -> bool {
            self.0.starts_with(base.as_ref().as_str())
        }
        pub fn canonicalize(&self) -> crate::io::Result<PathBuf> {
            Ok(self.clone())
        }
        pub fn to_string_lossy(&self) -> String {
            self.0.clone()
        }
        pub fn file_name(&self) -> Option<&str> {
            self.0.rsplit('/').next()
        }
        pub fn extension(&self) -> Option<&str> {
            self.file_name().and_then(|f| f.rsplit_once('.').map(|x| x.1))
        }
    }

    impl core::fmt::Display for PathBuf {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str(&self.0)
        }
    }

    impl From<&Path> for PathBuf {
        fn from(p: &Path) -> Self {
            PathBuf(String::from(p.as_str()))
        }
    }

    impl From<&str> for PathBuf {
        fn from(s: &str) -> Self {
            PathBuf(String::from(s))
        }
    }

    impl From<String> for PathBuf {
        fn from(s: String) -> Self {
            PathBuf(s)
        }
    }

    #[repr(transparent)]
    pub struct Path(str);

    impl Path {
        pub fn new<S: AsRef<str> + ?Sized>(s: &S) -> &Path {
            // SAFETY: `Path` is a transparent wrapper around `str`.
            let text: &str = AsRef::<str>::as_ref(s);
            // SAFETY: `Path` is a transparent wrapper around `str`.
            unsafe { &*(text as *const str as *const Path) }
        }
        pub fn as_str(&self) -> &str {
            &self.0
        }
        pub fn to_str(&self) -> Option<&str> {
            Some(&self.0)
        }
        pub fn to_string_lossy(&self) -> String {
            String::from(&self.0)
        }
        pub fn file_name(&self) -> Option<&str> {
            self.0.rsplit('/').next()
        }
        pub fn extension(&self) -> Option<&str> {
            self.file_name().and_then(|f| f.rsplit_once('.').map(|x| x.1))
        }
        pub fn display(&self) -> &Path {
            self
        }
        pub fn parent(&self) -> Option<&Path> {
            let idx = self.0.rfind('/')?;
            Some(Path::new(&self.0[..idx]))
        }
        pub fn join(&self, p: impl AsRef<Path>) -> PathBuf {
            let mut b = PathBuf::from(&self.0);
            b.push(p.as_ref().as_str());
            b
        }
        pub fn components(&self) -> Components<'_> {
            Components {
                inner: &self.0,
                done: false,
            }
        }
        pub fn exists(&self) -> bool {
            false
        }
        pub fn is_absolute(&self) -> bool {
            self.0.starts_with('/')
        }
        pub fn is_relative(&self) -> bool {
            !self.is_absolute()
        }
        pub fn to_path_buf(&self) -> PathBuf {
            PathBuf::from(&self.0)
        }
        pub fn starts_with(&self, base: impl AsRef<Path>) -> bool {
            self.0.starts_with(base.as_ref().as_str())
        }
        pub fn canonicalize(&self) -> crate::io::Result<PathBuf> {
            Ok(self.to_path_buf())
        }
    }

    impl alloc_crate::borrow::ToOwned for Path {
        type Owned = PathBuf;
        fn to_owned(&self) -> PathBuf {
            PathBuf::from(self.as_str())
        }
    }

    impl PartialEq for Path {
        fn eq(&self, other: &Path) -> bool {
            self.0 == other.0
        }
    }
    impl Eq for Path {}
    impl PartialOrd for Path {
        fn partial_cmp(&self, other: &Path) -> Option<core::cmp::Ordering> {
            Some(self.cmp(other))
        }
    }
    impl Ord for Path {
        fn cmp(&self, other: &Path) -> core::cmp::Ordering {
            self.0.cmp(&other.0)
        }
    }
    impl core::hash::Hash for Path {
        fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
            self.0.hash(state);
        }
    }

    impl core::ops::Deref for PathBuf {
        type Target = Path;
        fn deref(&self) -> &Path {
            Path::new(&self.0)
        }
    }

    impl core::borrow::Borrow<Path> for PathBuf {
        fn borrow(&self) -> &Path {
            Path::new(&self.0)
        }
    }

    impl PartialEq<Path> for PathBuf {
        fn eq(&self, other: &Path) -> bool {
            self.as_path() == other
        }
    }
    impl PartialEq<PathBuf> for Path {
        fn eq(&self, other: &PathBuf) -> bool {
            self == other.as_path()
        }
    }

    impl AsRef<str> for Path {
        fn as_ref(&self) -> &str {
            &self.0
        }
    }
    impl AsRef<Path> for Path {
        fn as_ref(&self) -> &Path {
            self
        }
    }
    impl AsRef<Path> for PathBuf {
        fn as_ref(&self) -> &Path {
            self.as_path()
        }
    }
    impl AsRef<Path> for str {
        fn as_ref(&self) -> &Path {
            Path::new(self)
        }
    }
    impl AsRef<Path> for String {
        fn as_ref(&self) -> &Path {
            Path::new(self)
        }
    }
    impl core::fmt::Display for Path {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str(&self.0)
        }
    }

    impl core::fmt::Debug for Path {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            core::fmt::Debug::fmt(&self.0, f)
        }
    }

    pub struct Components<'a> {
        inner: &'a str,
        done: bool,
    }

    impl<'a> Iterator for Components<'a> {
        type Item = &'a str;
        fn next(&mut self) -> Option<&'a str> {
            if self.done {
                return None;
            }
            let s = self.inner.trim_start_matches('/');
            if s.is_empty() {
                self.done = true;
                return None;
            }
            match s.find('/') {
                Some(i) => {
                    let part = &s[..i];
                    self.inner = &s[i + 1..];
                    Some(part)
                }
                None => {
                    self.done = true;
                    Some(s)
                }
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Component<'a> {
        Normal(&'a str),
        RootDir,
        ParentDir,
        CurDir,
    }

    impl<'a> Components<'a> {
        pub fn as_path(&self) -> &'a Path {
            Path::new(self.inner)
        }
    }

    #[allow(dead_code)]
    pub fn read(_p: &Path) -> crate::io::Result<Vec<u8>> {
        Err(crate::io::Error::new(
            crate::io::ErrorKind::Unsupported,
            "no filesystem in std shim",
        ))
    }
}

// ---------------------------------------------------------------------------
// fs stubs (all file loading goes through the FerrumOS host layer)
// ---------------------------------------------------------------------------
pub mod fs {
    pub use crate::io::File;

    pub fn read(_p: impl AsRef<crate::path::Path>) -> crate::io::Result<alloc_crate::vec::Vec<u8>> {
        Err(crate::io::Error::new(
            crate::io::ErrorKind::Unsupported,
            "no filesystem in std shim",
        ))
    }
    pub fn read_to_string(_p: impl AsRef<crate::path::Path>) -> crate::io::Result<alloc_crate::string::String> {
        Err(crate::io::Error::new(
            crate::io::ErrorKind::Unsupported,
            "no filesystem in std shim",
        ))
    }
}

// ---------------------------------------------------------------------------
// platform hooks, installed by the FerrumOS user runtime
// ---------------------------------------------------------------------------
pub mod platform {
    use core::sync::atomic::{AtomicUsize, Ordering};

    static NOW_NANOS: AtomicUsize = AtomicUsize::new(0);
    static EPOCH_NANOS: AtomicUsize = AtomicUsize::new(0);
    static RANDOM: AtomicUsize = AtomicUsize::new(0);
    static WRITE: AtomicUsize = AtomicUsize::new(0);
    static ABORT: AtomicUsize = AtomicUsize::new(0);
    static EXIT: AtomicUsize = AtomicUsize::new(0);

    pub fn set_now_nanos(f: fn() -> u64) {
        NOW_NANOS.store(f as usize, Ordering::Release);
    }
    pub fn set_epoch_nanos(f: fn() -> u64) {
        EPOCH_NANOS.store(f as usize, Ordering::Release);
    }
    pub fn set_random(f: fn() -> u64) {
        RANDOM.store(f as usize, Ordering::Release);
    }
    pub fn set_write(f: fn(&[u8])) {
        WRITE.store(f as usize, Ordering::Release);
    }
    pub fn set_abort(f: fn() -> !) {
        ABORT.store(f as usize, Ordering::Release);
    }
    pub fn set_exit(f: fn(i32) -> !) {
        EXIT.store(f as usize, Ordering::Release);
    }

    #[inline]
    pub fn now_nanos() -> u64 {
        let p = NOW_NANOS.load(Ordering::Acquire);
        if p == 0 {
            0
        } else {
            // SAFETY: only a `fn() -> u64` is ever stored.
            unsafe { core::mem::transmute::<usize, fn() -> u64>(p)() }
        }
    }

    #[inline]
    pub fn epoch_nanos() -> u64 {
        let p = EPOCH_NANOS.load(Ordering::Acquire);
        if p == 0 {
            0
        } else {
            // SAFETY: only a `fn() -> u64` is ever stored.
            unsafe { core::mem::transmute::<usize, fn() -> u64>(p)() }
        }
    }

    /// xorshift64* fallback when no hook is installed (deterministic).
    pub fn random_u64() -> u64 {
        let p = RANDOM.load(Ordering::Acquire);
        if p != 0 {
            // SAFETY: only a `fn() -> u64` is ever stored.
            return unsafe { core::mem::transmute::<usize, fn() -> u64>(p)() };
        }
        use core::sync::atomic::AtomicU64;
        static STATE: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);
        let mut x = STATE.load(Ordering::Relaxed);
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        STATE.store(x, Ordering::Relaxed);
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub fn random_f64() -> f64 {
        (random_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    pub fn write(bytes: &[u8]) {
        let p = WRITE.load(Ordering::Acquire);
        if p != 0 {
            // SAFETY: only a `fn(&[u8])` is ever stored.
            unsafe { core::mem::transmute::<usize, fn(&[u8])>(p)(bytes) }
        }
    }

    pub fn abort() -> ! {
        let p = ABORT.load(Ordering::Acquire);
        if p != 0 {
            // SAFETY: only a `fn() -> !` is ever stored.
            unsafe { core::mem::transmute::<usize, fn() -> !>(p)() }
        }
        loop {
            core::hint::spin_loop();
        }
    }

    pub fn exit(code: i32) -> ! {
        let p = EXIT.load(Ordering::Acquire);
        if p != 0 {
            // SAFETY: only a `fn(i32) -> !` is ever stored.
            unsafe { core::mem::transmute::<usize, fn(i32) -> !>(p)(code) }
        }
        abort()
    }
}

// ---------------------------------------------------------------------------
// prelude: injected into every module of every dependent crate
// ---------------------------------------------------------------------------
pub mod prelude {
    pub mod v1 {
        pub use core::prelude::v1::*;
        pub use alloc_crate::{
            borrow::ToOwned, boxed::Box, format, string::String, string::ToString, vec, vec::Vec,
        };
        pub use crate::math::FloatExt;
        pub use crate::{eprintln, print, println, thread_local};
        pub use crate::io::Write as _;
    }
    pub mod rust_2021 {
        pub use core::prelude::rust_2021::*;
        pub use alloc_crate::{
            borrow::ToOwned, boxed::Box, format, string::String, string::ToString, vec, vec::Vec,
        };
        pub use crate::math::FloatExt;
        pub use crate::{eprintln, print, println, thread_local};
        pub use crate::io::Write as _;
    }
    pub mod rust_2024 {
        pub use core::prelude::rust_2024::*;
        pub use alloc_crate::{
            borrow::ToOwned, boxed::Box, format, string::String, string::ToString, vec, vec::Vec,
        };
        pub use crate::math::FloatExt;
        pub use crate::{eprintln, print, println, thread_local};
        pub use crate::io::Write as _;
    }
    pub use v1 as rust_2015;
    pub use v1 as rust_2018;
}

// ---------------------------------------------------------------------------
// global allocator bridge
//
// The actual heap lives in the final binary (`user/js/heap.rs` on FerrumOS,
// or the host probe). Keeping the `#[global_allocator]` here lets Boa rlibs
// build for a no_std target; the final link resolves the `ferrum_*` symbols.
// ---------------------------------------------------------------------------
unsafe extern "Rust" {
    fn ferrum_alloc(size: usize, align: usize) -> *mut u8;
    fn ferrum_dealloc(ptr: *mut u8, size: usize, align: usize);
    fn ferrum_realloc(ptr: *mut u8, old_size: usize, align: usize, new_size: usize) -> *mut u8;
}

pub struct HookAlloc;

unsafe impl core::alloc::GlobalAlloc for HookAlloc {
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        // SAFETY: provided by the final binary.
        unsafe { ferrum_alloc(layout.size(), layout.align()) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: core::alloc::Layout) {
        // SAFETY: provided by the final binary.
        unsafe { ferrum_dealloc(ptr, layout.size(), layout.align()) }
    }
    unsafe fn realloc(
        &self,
        ptr: *mut u8,
        layout: core::alloc::Layout,
        new_size: usize,
    ) -> *mut u8 {
        // SAFETY: provided by the final binary.
        unsafe { ferrum_realloc(ptr, layout.size(), layout.align(), new_size) }
    }
}

#[global_allocator]
static FERRUM_ALLOC: HookAlloc = HookAlloc;

#[panic_handler]
fn ferrum_panic(info: &core::panic::PanicInfo<'_>) -> ! {
    use crate::fmt::Write as _;
    struct Sink;
    impl crate::fmt::Write for Sink {
        fn write_str(&mut self, s: &str) -> crate::fmt::Result {
            crate::platform::write(s.as_bytes());
            Ok(())
        }
    }
    let _ = write!(Sink, "\n[fatal] panic: {info}\n");
    crate::platform::exit(101)
}

