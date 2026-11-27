// Host-only unit harness for the FerrumOS HTTP/2 + HPACK decoder.
//
// Run via tests/browser/http2/run_unit.py (rustc --test), not in the guest.
// It supplies the two tiny `crate::` dependencies the real browser module
// uses so the exact production source is compiled and exercised.

extern crate alloc;

mod util {
    pub fn trim(mut s: &[u8]) -> &[u8] {
        while !s.is_empty() && matches!(s[0], b' ' | b'\t' | b'\r' | b'\n') {
            s = &s[1..];
        }
        while !s.is_empty() && matches!(s[s.len() - 1], b' ' | b'\t' | b'\r' | b'\n') {
            s = &s[..s.len() - 1];
        }
        s
    }

    pub fn eq_ci(a: &[u8], b: &[u8]) -> bool {
        a.len() == b.len()
            && a.iter()
                .zip(b.iter())
                .all(|(x, y)| x.to_ascii_lowercase() == y.to_ascii_lowercase())
    }
}

mod net {
    pub const PROTO_H1: u8 = 1;
    pub const PROTO_H2: u8 = 2;
}

// http2.rs decodes `content-encoding` through the shared gzip module.  Supply
// the same bounded scratch-mmap shim the real browser exports at crate root.
#[path = "../../../user/browser/gzip.rs"]
mod gzip;

static mut GZ_ARENA: [u8; 4 * 1024 * 1024] = [0; 4 * 1024 * 1024];

#[allow(dead_code)]
fn mmap(len: usize, _p: u32) -> isize {
    assert!(len <= unsafe { GZ_ARENA.len() });
    unsafe { core::ptr::addr_of_mut!(GZ_ARENA) as isize }
}

#[path = "../../../user/browser/hpack_tables.rs"]
mod hpack_tables;

#[path = "../../../user/browser/http2.rs"]
mod http2;
