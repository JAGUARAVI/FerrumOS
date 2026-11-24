//! Constant-time helpers and best-effort secret wiping.
//!
//! These routines are deliberately small and allocation-free so they can be
//! used from freestanding native programs as well as host tests.
//!
//! Honest boundary: constant-time comparison removes the obvious byte-wise
//! early-exit leak in this userland code.  FerrumOS does not claim a
//! compiler-level constant-time guarantee (LLVM may transform ordinary loops)
//! and there is no hardware side-channel validation.  The volatile reads and
//! writes below are a best-effort hardening measure, not a proof.

use core::sync::atomic::{compiler_fence, Ordering};

/// Compare two byte strings without an early exit on the first differing byte.
///
/// The length is treated as public (PHC tags have a public length); a length
/// mismatch returns `false`.
#[inline(never)]
pub fn eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    compiler_fence(Ordering::SeqCst);
    // A volatile read keeps the accumulated value observable to the caller.
    unsafe { core::ptr::read_volatile(&diff) == 0 }
}

/// Best-effort wipe of a byte slice.
#[inline(never)]
pub fn wipe_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// Best-effort wipe of a 64-bit word slice (Argon2 memory).
#[inline(never)]
pub fn wipe_words(buf: &mut [u64]) {
    for w in buf.iter_mut() {
        unsafe { core::ptr::write_volatile(w, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}
