//! Host-side prototypes for Rust-only leverage in FerrumOS.
//!
//! This crate is deliberately *not* linked into the kernel.  It isolates
//! four mechanisms the kernel currently does without:
//!
//! * `lock`: a lock that owns its data, so `static mut` and "data protected by
//!   convention" become "data protected by the type system".
//! * `frame`: owning physical frames and direction-typed DMA buffers, so a
//!   double free / use-after-free is a compile error rather than a review
//!   comment.
//! * `user`: typed, move-only user pointers and copy directions, so a TOCTOU
//!   re-read or a `bool` read from arbitrary bytes is not expressible.
//! * `wait`: an intrusive, pinned wait queue, so a waiter's address is stable
//!   for as long as it is queued and queue membership is unique.
//! * `fd`: generation-checked, `Arc`-owned open-file descriptions, replacing
//!   the raw `*mut OpenFile` + manual `open_ref`/`open_put` protocol.
//!
//! Every module has tests that run under Miri, and the doctests marked
//! `compile_fail` are the negative half of the argument.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(clippy::undocumented_unsafe_blocks)]

pub mod fd;
pub mod frame;
pub mod layout;
pub mod lock;
pub mod user;
pub mod wait;
