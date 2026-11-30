//! Typed, move-only user-memory access.
//!
//! FerrumOS exposes `unsafe fn copy_to_user(pml4, va, &[u8])` and
//! `read_user(pml4, va, &mut [u8])`; callers pass raw `u64` addresses and
//! separately remember the structure size.  Two mistakes are common and are
//! not caught by the compiler:
//!
//! * validate a `u32` and then copy `size_of::<u64>()` bytes (or the reverse);
//! * call `read` twice on the same address and use the second, attacker-
//!   controlled value (TOCTOU).
//!
//! `UserPtr<T>` is an integer, not a pointer: it cannot be dereferenced.  A
//! checked `UserSlice<T, D>` has exactly `size_of::<T>()` bytes, is
//! move-only, and its `read`/`write` consume it.  The direction parameter
//! prevents writing through a read-only check.

use core::cell::RefCell;
use core::marker::PhantomData;
use core::mem::{size_of, MaybeUninit};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault;

pub trait UserMemory {
    fn validate(&self, addr: u64, len: usize) -> bool;
    fn read(&self, addr: u64, out: &mut [u8]) -> Result<(), Fault>;
    fn write(&self, addr: u64, data: &[u8]) -> Result<(), Fault>;
}

pub struct In;
pub struct Out;
pub struct InOut;

/// A user virtual address plus the type it is supposed to contain.
///
/// Constructing one is safe; it is just an integer.  The only operation that
/// touches memory is `check`, which produces a move-only [`UserSlice`].
pub struct UserPtr<T> {
    addr: u64,
    _pd: PhantomData<fn() -> T>,
}

/// ```compile_fail
/// use rust_leverage::user::*;
/// let mem = MockUser::new(16);
/// let s = UserPtr::<u32>::new(0x1000).check::<_, In>(&mem).unwrap();
/// let _ = s.read().unwrap();
/// let _ = s.read().unwrap(); // the slice is move-only: no TOCTOU re-read
/// ```
///
/// ```compile_fail
/// use rust_leverage::user::*;
/// let mem = MockUser::new(16);
/// // `bool` has invalid bit patterns, so it is not `FromUserBytes`.
/// let _ = UserPtr::<bool>::new(0x1000).check::<_, In>(&mem).unwrap().read();
/// ```
///
/// ```compile_fail
/// use rust_leverage::user::*;
/// let mem = MockUser::new(16);
/// let s = UserPtr::<u32>::new(0x1000).check::<_, In>(&mem).unwrap();
/// s.write(&1); // an In slice cannot be written
/// ```
impl<T> UserPtr<T> {
    pub fn new(addr: u64) -> Self {
        Self {
            addr,
            _pd: PhantomData,
        }
    }

    pub fn addr(&self) -> u64 {
        self.addr
    }

    pub fn check<M: UserMemory, D>(self, mem: &M) -> Result<UserSlice<'_, M, T, D>, Fault> {
        if !mem.validate(self.addr, size_of::<T>()) {
            return Err(Fault);
        }
        Ok(UserSlice {
            mem,
            addr: self.addr,
            _pd: PhantomData,
        })
    }
}

pub struct UserSlice<'a, M: UserMemory, T, D> {
    mem: &'a M,
    addr: u64,
    _pd: PhantomData<fn() -> (T, D)>,
}

impl<'a, M: UserMemory, T: FromUserBytes, D> UserSlice<'a, M, T, D>
where
    D: Readable,
{
    /// Read the whole value.  Consumes the slice: a second read from the same
    /// address requires constructing a new `UserPtr`, which is the explicit
    /// TOCTOU decision the caller must make.
    pub fn read(self) -> Result<T, Fault> {
        let mut out = MaybeUninit::<T>::uninit();
        let bytes = unsafe {
            core::slice::from_raw_parts_mut(out.as_mut_ptr() as *mut u8, size_of::<T>())
        };
        self.mem.read(self.addr, bytes)?;
        // SAFETY: `T: FromUserBytes` promises every bit pattern is a valid T,
        // and `read` filled all `size_of::<T>()` bytes.
        Ok(unsafe { out.assume_init() })
    }
}

impl<'a, M: UserMemory, T: IntoUserBytes, D> UserSlice<'a, M, T, D>
where
    D: Writable,
{
    /// Write the whole value.  Consumes the slice.
    pub fn write(self, value: &T) -> Result<(), Fault> {
        let bytes = unsafe {
            core::slice::from_raw_parts(value as *const T as *const u8, size_of::<T>())
        };
        self.mem.write(self.addr, bytes)
    }
}

pub trait Readable {}
impl Readable for In {}
impl Readable for InOut {}
pub trait Writable {}
impl Writable for Out {}
impl Writable for InOut {}

/// Types for which every bit pattern is valid.  `bool`, references, `char`,
/// `NonZero*` and enums with invalid discriminants deliberately do not
/// implement it.
pub unsafe trait FromUserBytes {}
/// Types that are safe to expose byte-for-byte.
pub unsafe trait IntoUserBytes {}

macro_rules! pod {
    ($($t:ty),* $(,)?) => {$(
        unsafe impl FromUserBytes for $t {}
        unsafe impl IntoUserBytes for $t {}
    )*};
}
pod!(u8, u16, u32, u64, i8, i16, i32, i64, usize, isize);

/// A fixed-size array of bytes is always valid.
unsafe impl<const N: usize> FromUserBytes for [u8; N] {}
unsafe impl<const N: usize> IntoUserBytes for [u8; N] {}

/// A mock user address space: linear bytes starting at `base`, with an
/// optional fault window.
pub struct MockUser {
    mem: RefCell<Vec<u8>>,
    base: u64,
    fault: Option<(u64, u64)>,
}

impl MockUser {
    pub fn new(len: usize) -> Self {
        Self {
            mem: RefCell::new(vec![0; len]),
            base: 0x1000,
            fault: None,
        }
    }
    pub fn fault_window(mut self, start: u64, len: u64) -> Self {
        self.fault = Some((start, start + len));
        self
    }
    pub fn bytes_mut(&self) -> core::cell::RefMut<'_, Vec<u8>> {
        self.mem.borrow_mut()
    }
    fn range(&self, addr: u64, len: usize) -> Option<(usize, usize)> {
        let off = addr.checked_sub(self.base)? as usize;
        let end = off.checked_add(len)?;
        if end > self.mem.borrow().len() {
            return None;
        }
        if let Some((s, e)) = self.fault {
            let a = addr;
            let b = addr + len as u64;
            if a < e && b > s {
                return None;
            }
        }
        Some((off, end))
    }
}

impl UserMemory for MockUser {
    fn validate(&self, addr: u64, len: usize) -> bool {
        self.range(addr, len).is_some()
    }
    fn read(&self, addr: u64, out: &mut [u8]) -> Result<(), Fault> {
        let (off, end) = self.range(addr, out.len()).ok_or(Fault)?;
        out.copy_from_slice(&self.mem.borrow()[off..end]);
        Ok(())
    }
    fn write(&self, addr: u64, data: &[u8]) -> Result<(), Fault> {
        let (off, end) = self.range(addr, data.len()).ok_or(Fault)?;
        self.mem.borrow_mut()[off..end].copy_from_slice(data);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_and_write_typed() {
        let mem = MockUser::new(64);
        mem.bytes_mut()[0..8].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
        let p = UserPtr::<u64>::new(0x1000);
        let s = p.check::<_, In>(&mem).unwrap();
        assert_eq!(s.read().unwrap(), 0x1122_3344_5566_7788);

        let p = UserPtr::<u32>::new(0x1008);
        p.check::<_, Out>(&mem).unwrap().write(&0xdead_beef).unwrap();
        assert_eq!(&mem.bytes_mut()[8..12], &0xdead_beefu32.to_le_bytes());
    }

    #[test]
    fn fault_is_reported_before_copy() {
        let mem = MockUser::new(16).fault_window(0x1000, 4);
        assert!(UserPtr::<u32>::new(0x1000).check::<_, In>(&mem).is_err());
        assert!(UserPtr::<u32>::new(0x1004).check::<_, In>(&mem).is_ok());
        assert!(UserPtr::<u64>::new(0x100c).check::<_, In>(&mem).is_err());
    }

    #[test]
    fn inout_can_both() {
        let mem = MockUser::new(16);
        let p = UserPtr::<u32>::new(0x1000);
        let s = p.check::<_, InOut>(&mem).unwrap();
        s.write(&7).unwrap();
        let s = UserPtr::<u32>::new(0x1000).check::<_, InOut>(&mem).unwrap();
        assert_eq!(s.read().unwrap(), 7);
    }
}
