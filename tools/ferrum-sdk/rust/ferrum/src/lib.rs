//! `ferrum` — the FerrumOS native SDK runtime crate.
//!
//! This crate is the Rust half of the SDK: it maps printing, file I/O,
//! allocation, time and process calls onto the **native** FerrumOS ABI
//! (`syscall` with the numbers in [`ferrum-abi`](https://example.invalid); the
//! canonical source is `user/userlib.rs`).  It never issues a Linux syscall
//! number.
//!
//! # Shape
//!
//! * `#![no_std]` and `extern crate alloc`; the global allocator forwards to
//!   the SDK's C `malloc`/`free`, so Rust and C share one heap.
//! * The panic handler writes to fd 2 and exits 101.
//! * `main` is `#[no_mangle] pub extern "C" fn main() -> i32` (or
//!   `-> ()`); the C `crt0` calls it, so a Rust program and a C program have
//!   exactly the same startup path.
//!
//! # What is deliberately missing
//!
//! No `std`, no threads, no `TcpStream`, no `File` in the `std::fs` sense, no
//! `println!` formatting of `f64` (there is no float formatter), no async
//! runtime.  The macros and helpers here are the whole surface.

#![no_std]
#![allow(clippy::missing_safety_doc)]

extern crate alloc;

pub mod abi;
pub mod alloc_shim;
pub mod fs;
pub mod io;
pub mod process;
pub mod sync;
pub mod time;

pub use abi as sys;

/// `argc`/`argv` from the native startup contract.  The SDK's Rust programs
/// link the C crt0, which publishes these through the `ferrum` runtime
/// object; the C `main(argc, argv, envp)` path is what normally consumes them.
extern "C" {
    static ferrum_sdk_argc: i32;
    static ferrum_sdk_argv: *const *const u8;
}

#[inline]
pub fn ferrum_argc() -> usize {
    unsafe { ferrum_sdk_argc.max(0) as usize }
}

#[inline]
pub fn ferrum_argv() -> *const *const u8 {
    unsafe { ferrum_sdk_argv }
}

/// Publish a `main` that returns `()`: the SDK crt0 only reads the return
/// value, so a binary that ends with `() -> ()` exits 0.
#[macro_export]
macro_rules! ferrum_entry {
    ($body:block) => {
        #[no_mangle]
        pub extern "C" fn main() -> i32 {
            $body;
            0
        }
    };
}
