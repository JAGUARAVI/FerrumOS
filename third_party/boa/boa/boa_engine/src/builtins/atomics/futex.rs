//! `Atomics.wait`/`Atomics.notify` support for FerrumOS.
//!
//! FerrumOS is a single-core, single-threaded-per-task system: there is no
//! agent cluster and native `Atomics.wait` cannot block the only thread. This
//! module keeps the ECMAScript surface (`not-equal` / `timed-out` / `ok`) and
//! the value comparison, but a matching wait reports `timed-out` immediately
//! instead of parking the CPU. `notify` is a no-op returning zero waiters.
//!
//! This is a deliberate, documented reduction of Boa's futex emulation; it is
//! enough for feature detection and for code that only uses Atomics on a
//! single agent, and it never deadlocks the event loop.

#![deny(unsafe_op_in_unsafe_fn)]

use std::sync::atomic::Ordering;

use crate::{
    Context, JsResult,
    builtins::{
        array_buffer::{SharedArrayBuffer, utils::SliceRef},
        promise::ResolvingFunctions,
        typed_array::Element,
    },
    sys::time::Duration,
};
use boa_string::JsString;

/// The result of the [`wait`] and [`wait_async`] functions.
#[derive(Debug, Clone, Copy)]
pub(super) enum AtomicsWaitResult {
    NotEqual,
    TimedOut,
    Ok,
}

impl AtomicsWaitResult {
    pub(super) fn to_js_string(self) -> JsString {
        match self {
            AtomicsWaitResult::NotEqual => crate::js_string!("not-equal"),
            AtomicsWaitResult::TimedOut => crate::js_string!("timed-out"),
            AtomicsWaitResult::Ok => crate::js_string!("ok"),
        }
    }
}

/// Synchronous wait: compares the current value and immediately times out.
///
/// # Safety
///
/// `buffer` must contain at least `size_of::<E>()` bytes at `offset`.
pub(super) unsafe fn wait<E: Element + PartialEq>(
    buffer: &SharedArrayBuffer,
    buf_len: usize,
    offset: usize,
    check: E,
    _timeout: Option<Duration>,
) -> JsResult<AtomicsWaitResult> {
    let buffer = &buffer.bytes_with_len(buf_len)[offset..];
    // SAFETY: guaranteed by the caller.
    let value = unsafe { E::read(SliceRef::AtomicSlice(buffer)).load(Ordering::SeqCst) };
    if check != value {
        Ok(AtomicsWaitResult::NotEqual)
    } else {
        Ok(AtomicsWaitResult::TimedOut)
    }
}

/// Async wait: resolves as `timed-out` immediately, without queueing a job.
///
/// # Safety
///
/// Same contract as [`wait`].
pub(super) unsafe fn wait_async<E: Element + PartialEq>(
    buffer: &SharedArrayBuffer,
    buf_len: usize,
    offset: usize,
    check: E,
    timeout: Option<Duration>,
    _functions: ResolvingFunctions,
    _context: &mut Context,
) -> JsResult<AtomicsWaitResult> {
    // SAFETY: forwarded from the caller.
    unsafe { wait(buffer, buf_len, offset, check, timeout) }
}

/// No waiters can exist, so there is nothing to wake.
pub(super) fn notify(
    _buffer: &SharedArrayBuffer,
    _offset: usize,
    _count: u64,
) -> JsResult<u64> {
    Ok(0)
}
