//! Layout and niche facts used by the report.
//!
//! Rust guarantees the null-pointer niche for `Option<&T>`, `Option<Box<T>>`
//! and `Option<NonNull<T>>`; C has no equivalent guarantee for a struct that
//! contains a pointer.  This module makes the sizes compile-time assertions,
//! and its `layout` binary prints the table used in REPORT.md.

use core::mem::size_of;
use core::num::NonZeroU32;
use core::ptr::NonNull;

// Null-pointer niches: no tag byte.
const _: [(); 8] = [(); size_of::<Option<NonNull<u8>>>()];
const _: [(); 8] = [(); size_of::<Option<&'static u8>>()];
const _: [(); 8] = [(); size_of::<Option<Box<u8>>>()];

// Integer niches: `Option<NonZeroU32>` is four bytes, not eight.
const _: [(); 4] = [(); size_of::<Option<NonZeroU32>>()];
const _: [(); 2] = [(); size_of::<Option<core::num::NonZeroU16>>()];
const _: [(); 1] = [(); size_of::<Option<bool>>()];

// A `Result` whose error is a non-zero errno fits in four bytes; a plain u32
// error forces a tag and eight bytes.
const _: [(); 4] = [(); size_of::<Result<(), NonZeroU32>>()];
const _: [(); 8] = [(); size_of::<Result<(), u32>>()];

// An internal enum with a 64-bit payload needs a tag; `Option<NonNull<u64>>`
// does not.
const _: [(); 16] = [(); size_of::<PlainOption>()];
const _: [(); 8] = [(); size_of::<Option<NonNull<u64>>>()];

#[derive(Clone, Copy)]
pub enum PlainOption {
    None,
    Some(u64),
}

/// The live `FdEntry` is 16 bytes: pointer + generation + flags.
#[repr(C)]
pub struct FdEntryRaw {
    pub open: *mut u8,
    pub gen: u32,
    pub flags: u32,
}

/// The same entry with a niche pointer.  It is still 16 bytes, but the null
/// value is now unrepresentable in the `Some` case and the generation check
/// is the only remaining dynamic check.
#[repr(C)]
pub struct FdEntryNiche {
    pub open: Option<NonNull<u8>>,
    pub gen: u32,
    pub flags: u32,
}

const _: [(); 16] = [(); size_of::<FdEntryRaw>()];
const _: [(); 16] = [(); size_of::<FdEntryNiche>()];

/// A small `repr(C)` enum keeps an explicit tag even when a niche exists.
#[repr(C)]
pub enum ReprCState {
    Empty,
    Ready(u32),
}

#[derive(Clone, Copy)]
pub enum RustState {
    Empty,
    Ready(u32),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn niche_sizes_hold() {
        assert_eq!(size_of::<Option<NonNull<u8>>>(), 8);
        assert_eq!(size_of::<Option<NonZeroU32>>(), 4);
        assert_eq!(size_of::<Result<(), NonZeroU32>>(), 4);
        assert_eq!(size_of::<Result<(), u32>>(), 8);
        assert_eq!(size_of::<FdEntryRaw>(), 16);
        assert_eq!(size_of::<FdEntryNiche>(), 16);
        // These are representative, not guarantees for every compiler
        // version; the test exists to catch a surprise on this toolchain.
        assert!(size_of::<Option<ReprCState>>() >= size_of::<ReprCState>());
        assert!(size_of::<Option<RustState>>() <= size_of::<Option<ReprCState>>());
    }
}
