// Native-ABI Rust proof for the in-guest toolchain gate.
//
// Built by /disk/tc/wrap/ferrum-rustc inside FerrumOS: no_std + alloc, the
// `ferrum` crate over the native syscall ABI, linked by the guest ld.lld into
// a static ET_EXEC at 0x10000400000.  It must run through the kernel's native
// loader (`run`), not the Linux ABI (`linux`).
#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use ferrum::{fs, io, process};

#[no_mangle]
pub extern "C" fn main() -> i32 {
    let mut v: Vec<u64> = Vec::new();
    for i in 0..256u64 {
        v.push(i * 3);
    }
    let sum: u64 = v.iter().sum();
    let text: String = format!("native-rust len={} sum={}", v.len(), sum);
    ferrum::println!("NATIVE-RUST {}", text);
    if v.len() != 256 || sum != (0..256u64).map(|i| i * 3).sum::<u64>() {
        ferrum::println!("NATIVE-RUST FAIL");
        return 1;
    }
    let path = "/tmp/native-rust-probe.txt";
    let payload = b"native rust in guest\n";
    if fs::write_file(path, payload).is_err() {
        ferrum::println!("NATIVE-RUST FAIL write");
        return 1;
    }
    match fs::read_file(path) {
        Ok(bytes) if bytes == payload => {}
        _ => {
            ferrum::println!("NATIVE-RUST FAIL read");
            return 1;
        }
    }
    let _ = fs::unlink(path);
    let _ = io::write_all(1, b"NATIVE-RUST file ok\n");
    ferrum::println!("NATIVE-RUST pid={} uname={}", process::pid(),
                     process::uname());
    ferrum::println!("NATIVE-RUST OK");
    0
}
