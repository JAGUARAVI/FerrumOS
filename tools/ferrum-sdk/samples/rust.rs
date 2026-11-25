//! rust.rs -- Rust SDK sample: println!, Vec/String allocation, file I/O.
//!
//! Build with:  ferrum-rustc samples/rust.rs -o sdk-rust
//!
//! Expected guest markers:
//!   FERRUM-SDK-RUST hello pid=...
//!   FERRUM-SDK-RUST alloc ok len=...
//!   FERRUM-SDK-RUST file ok
//!   FERRUM-SDK-RUST OK

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use ferrum::{fs, io, process};

#[no_mangle]
pub extern "C" fn main() -> i32 {
    ferrum::println!("FERRUM-SDK-RUST hello pid={}", process::pid());
    ferrum::println!("FERRUM-SDK-RUST uname={}", process::uname());

    // Allocation: a Vec grown through the shared C heap, plus a String built
    // with format! (proves the `alloc` crate is really linked).
    let mut v: Vec<u64> = Vec::new();
    for i in 0..1000u64 {
        v.push(i * 7);
    }
    let mut sum = 0u64;
    for x in &v {
        sum += *x;
    }
    let s: String = format!("sum={} len={} last={}", sum, v.len(), v[v.len() - 1]);
    ferrum::println!("FERRUM-SDK-RUST alloc ok {}", s);
    if sum != (0..1000u64).map(|i| i * 7).sum::<u64>() || v.len() != 1000 {
        ferrum::println!("FERRUM-SDK-RUST FAIL alloc");
        return 1;
    }

    // File I/O: write, read back, compare, remove.
    let path = "/tmp/sdk-rust.txt";
    let payload = b"rust native sdk payload\n";
    if let Err(e) = fs::write_file(path, payload) {
        ferrum::println!("FERRUM-SDK-RUST FAIL write_file err={}", e);
        return 1;
    }
    match fs::read_file(path) {
        Ok(bytes) => {
            if bytes != payload {
                ferrum::println!("FERRUM-SDK-RUST FAIL read mismatch len={}", bytes.len());
                return 1;
            }
        }
        Err(e) => {
            ferrum::println!("FERRUM-SDK-RUST FAIL read_file err={}", e);
            return 1;
        }
    }
    match fs::stat_meta(path) {
        Ok(meta) => {
            if meta.size != payload.len() as u64 {
                ferrum::println!("FERRUM-SDK-RUST FAIL stat size={}", meta.size);
                return 1;
            }
        }
        Err(e) => {
            ferrum::println!("FERRUM-SDK-RUST FAIL stat_meta err={}", e);
            return 1;
        }
    }
    if fs::unlink(path).is_err() {
        ferrum::println!("FERRUM-SDK-RUST FAIL unlink");
        return 1;
    }
    ferrum::println!("FERRUM-SDK-RUST file ok");

    // Timers: monotonic clock advances.
    let t0 = ferrum::time::uptime_ms();
    ferrum::process::sleep_ms(20);
    let t1 = ferrum::time::uptime_ms();
    if t1 < t0 {
        ferrum::println!("FERRUM-SDK-RUST FAIL clock regressed");
        return 1;
    }
    ferrum::println!("FERRUM-SDK-RUST clock ok {}ms", t1 - t0);

    // A raw native write through the io helper (no formatting machinery).
    let _ = io::write_all(1, b"FERRUM-SDK-RUST raw write ok\n");

    ferrum::println!("FERRUM-SDK-RUST OK");
    0
}
