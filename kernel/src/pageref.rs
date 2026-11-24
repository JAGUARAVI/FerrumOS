//! Compatibility API for the dense physical-frame database.
//!
//! The former 1 MiB sparse hash and its global IRQ spinlock are gone.  The
//! COW/fork/teardown call sites keep these names while `frame.rs` owns the
//! per-PFN metadata, lock-free refcounts and the later owner/rmap fields.

pub fn add(pa: u64) -> bool {
    crate::frame::ref_add(pa)
}

pub fn drop(pa: u64) -> bool {
    crate::frame::ref_drop(pa)
}

pub fn refs(pa: u64) -> u32 {
    crate::frame::refs(pa)
}

pub fn remove(pa: u64) {
    crate::frame::remove(pa)
}

pub fn stats() -> (u32, u32) {
    crate::frame::stats()
}
