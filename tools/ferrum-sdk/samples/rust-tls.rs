//! rust-tls.rs -- a Rust program with a `#[thread_local]` static.
//!
//! `#[thread_local]` is unstable on stable rustc, so the SDK documents that
//! Rust TLS is available but requires the attribute under
//! `RUSTC_BOOTSTRAP` (which `ferrum-rustc` already sets for the custom
//! target).  The point of the sample is that the driver notices `.tdata` in
//! the *Rust* object and selects `ferrum-tls.ld`, so the image carries a real
//! PT_TLS instead of silently dropping the variable.
//!
//! Expected guest markers:
//!   FERRUM-SDK-RUSTTLS init ok
//!   FERRUM-SDK-RUSTTLS OK

#![no_std]
#![no_main]
#![feature(thread_local)]

#[thread_local]
static mut TLS_COUNTER: u64 = 0xA5A5_1234_DEAD_BEEF;

#[thread_local]
static mut TLS_ZERO: u64 = 0;

#[no_mangle]
pub extern "C" fn main() -> i32 {
    unsafe {
        if TLS_COUNTER != 0xA5A5_1234_DEAD_BEEF {
            ferrum::println!("FERRUM-SDK-RUSTTLS tdata wrong: {:#x}", TLS_COUNTER);
            return 1;
        }
        if TLS_ZERO != 0 {
            ferrum::println!("FERRUM-SDK-RUSTTLS tbss not zero");
            return 1;
        }
        TLS_ZERO = 7;
        TLS_COUNTER = TLS_COUNTER.wrapping_add(1);
        if TLS_ZERO != 7 || TLS_COUNTER != 0xA5A5_1234_DEAD_BEF0 {
            ferrum::println!("FERRUM-SDK-RUSTTLS write-back failed");
            return 1;
        }
    }
    ferrum::println!("FERRUM-SDK-RUSTTLS init ok");
    ferrum::println!("FERRUM-SDK-RUSTTLS OK");
    0
}
