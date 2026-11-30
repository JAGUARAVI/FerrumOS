//! Print the layout facts used by REPORT.md.
//!
//! `cargo run --release --bin layout`

use core::mem::{align_of, size_of};
use core::num::NonZeroU32;
use core::ptr::NonNull;
use rust_leverage::layout::*;

fn row(name: &str, size: usize, align: usize) {
    println!("{name:<44} {size:>5} B  align {align:>3}");
}

fn main() {
    row("Option<NonNull<u8>>", size_of::<Option<NonNull<u8>>>(), align_of::<Option<NonNull<u8>>>());
    row("Option<&u8>", size_of::<Option<&u8>>(), align_of::<Option<&u8>>());
    row("Option<Box<u8>>", size_of::<Option<Box<u8>>>(), align_of::<Option<Box<u8>>>());
    row("Option<NonZeroU32>", size_of::<Option<NonZeroU32>>(), align_of::<Option<NonZeroU32>>());
    row("Option<bool>", size_of::<Option<bool>>(), align_of::<Option<bool>>());
    row("Result<(), NonZeroU32>", size_of::<Result<(), NonZeroU32>>(), align_of::<Result<(), NonZeroU32>>());
    row("Result<(), u32>", size_of::<Result<(), u32>>(), align_of::<Result<(), u32>>());
    row("PlainOption (None | Some(u64))", size_of::<PlainOption>(), align_of::<PlainOption>());
    row("Option<NonNull<u64>>", size_of::<Option<NonNull<u64>>>(), align_of::<Option<NonNull<u64>>>());
    row("FdEntryRaw", size_of::<FdEntryRaw>(), align_of::<FdEntryRaw>());
    row("FdEntryNiche", size_of::<FdEntryNiche>(), align_of::<FdEntryNiche>());
    row("ReprCState", size_of::<ReprCState>(), align_of::<ReprCState>());
    row("Option<ReprCState>", size_of::<Option<ReprCState>>(), align_of::<Option<ReprCState>>());
    row("RustState", size_of::<RustState>(), align_of::<RustState>());
    row("Option<RustState>", size_of::<Option<RustState>>(), align_of::<Option<RustState>>());
}
