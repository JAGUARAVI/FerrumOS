// FerrumOS native JavaScript runtime.
//
//   js -e 'CODE'
//   js /disk/script.js
//
// Links the vendored no_std Boa 0.21.1 engine (third_party/boa) directly into
// a native ring-3 program.  No Linux ABI, no glibc, no dynamic linker: every
// syscall goes through int 0x80.
#![no_std]
#![no_main]
#![allow(static_mut_refs)]

extern crate alloc;
extern crate std;

#[path = "../js/heap.rs"]
mod heap;
#[path = "../js/rt.rs"]
mod rt;
#[path = "../js/host.rs"]
mod host;
#[path = "../js/dom.rs"]
mod dom;

// Reuse the in-tree browser's bounded HTTP/1.1 client (no TLS) and its
// no-allocation helpers.  They only depend on these syscall symbols.
#[path = "../browser/util.rs"]
mod util;
#[path = "../browser/gzip.rs"]
mod gzip;
#[path = "../browser/net.rs"]
mod net;
pub use rt::{close, syscall2, syscall3, syscall4};

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    host::run(argc, argv)
}
