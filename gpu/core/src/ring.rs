//! Command rings and fences.
//!
//! Both vendors use a circular buffer of command packets with two
//! monotonically advancing indices: the driver's write pointer and the
//! engine's read pointer.  The ring below is vendor-neutral; the packet
//! *format* lives in [`crate::regs_amd`] and [`crate::regs_nv`].
//!
//! A fence is a 64-bit sequence number written by the engine into a
//! dedicated memory slot when it reaches a submission.  The driver waits on
//! that slot — polled (bounded) or, on a real interrupt-capable path, woken
//! by the ring's completion interrupt.  The fence object here is the
//! bookkeeping both paths share; the kernel glue connects it to `syncobj`.

use alloc::collections::VecDeque;

use crate::{GpuError, GpuResult};

/// Byte offsets inside a fence slot.
pub const FENCE_SEQ_OFF: usize = 0;
pub const FENCE_SIZE: usize = 64;

/// Monotonic fence counter with a wrap-safe "reached" comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fence {
    /// Last sequence submitted by the driver.
    pub emitted: u64,
    /// Last sequence observed complete.
    pub completed: u64,
}

impl Fence {
    pub const fn new() -> Self {
        Fence {
            emitted: 0,
            completed: 0,
        }
    }

    /// Allocate the next sequence and return it.
    pub fn emit(&mut self) -> GpuResult<u64> {
        let next = self.emitted.checked_add(1).ok_or(GpuError::RingFull)?;
        self.emitted = next;
        Ok(next)
    }

    /// Record a sequence the engine reported.
    pub fn complete(&mut self, seq: u64) {
        if seq > self.completed {
            self.completed = seq;
        }
    }

    pub fn pending(&self) -> u64 {
        self.emitted.saturating_sub(self.completed)
    }

    pub fn idle(&self) -> bool {
        self.pending() == 0
    }
}

impl Default for Fence {
    fn default() -> Self {
        Self::new()
    }
}

/// One submitted batch of commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Submission {
    /// Sequence the fence slot will hold when this batch retires.
    pub seq: u64,
    /// Byte offset of this batch inside the ring.
    pub ring_offset: u64,
    /// Bytes written.
    pub bytes: u64,
    /// GPU address of a buffer whose contents must be copied by the engine,
    /// or 0 for a pure register/packet submission.
    pub ib_addr: u64,
}

/// A bounded circular command ring.
pub struct Ring {
    /// Ring size in bytes; a power of two so masking replaces modulo.
    mask: u64,
    /// Driver's write cursor, in bytes, unbounded (masked on access).
    write: u64,
    /// Engine's last observed read cursor, in bytes, unbounded.
    read: u64,
    /// Batches submitted but not yet observed complete, oldest first.
    inflight: VecDeque<Submission>,
    /// Bytes consumed by the most recent wrap padding.
    wrapped: bool,
    /// Ring memory isn't owned here; `base` is the GPU address the engine
    /// uses and the size is fixed at construction.
    base: u64,
    fence: Fence,
}

impl Ring {
    /// `bytes` must be a power of two and at least 4 KiB.
    pub fn new(base: u64, bytes: u64) -> GpuResult<Self> {
        if bytes < 4096 || !bytes.is_power_of_two() {
            return Err(GpuError::BadBlob);
        }
        Ok(Ring {
            mask: bytes - 1,
            write: 0,
            read: 0,
            inflight: VecDeque::new(),
            wrapped: false,
            base,
            fence: Fence::new(),
        })
    }

    pub fn base(&self) -> u64 {
        self.base
    }

    pub fn size(&self) -> u64 {
        self.mask + 1
    }

    pub fn fence(&self) -> Fence {
        self.fence
    }

    /// Bytes the engine has not consumed yet.
    pub fn used(&self) -> u64 {
        self.write - self.read
    }

    pub fn space(&self) -> u64 {
        self.size() - self.used()
    }

    /// Reserve `bytes` contiguous ring space, returning the byte offset and
    /// advancing the write cursor.  A batch never straddles the wrap point:
    /// if it does not fit before the end, the ring inserts a no-op pad and
    /// restarts at offset 0.  Returns `RingFull` if even a fresh ring cannot
    /// hold the batch.
    pub fn reserve(&mut self, bytes: u64) -> GpuResult<u64> {
        if bytes == 0 || bytes > self.size() - 64 {
            return Err(GpuError::RingFull);
        }
        if self.used() + bytes > self.size() {
            return Err(GpuError::RingFull);
        }
        let pos = self.write & self.mask;
        if pos + bytes > self.size() {
            // Pad to the end.  The engine sees a count-0 packet written by
            // the caller; the offset it resumes at is 0.
            let pad = self.size() - pos;
            self.write += pad;
            self.wrapped = true;
            return self.reserve(bytes);
        }
        let off = pos;
        self.write += bytes;
        Ok(off)
    }

    /// Record a submission whose commands were already written at
    /// `ring_offset`.  Returns the fence sequence to wait on.
    pub fn submit(&mut self, ring_offset: u64, bytes: u64, ib_addr: u64) -> GpuResult<u64> {
        if ring_offset + bytes > self.size() {
            return Err(GpuError::RingFull);
        }
        let seq = self.fence.emit()?;
        self.inflight.push_back(Submission {
            seq,
            ring_offset,
            bytes,
            ib_addr,
        });
        Ok(seq)
    }

    /// Complete every submission up to and including `seq`, as the engine's
    /// interrupt or polled read pointer says.
    pub fn complete_through(&mut self, seq: u64) -> u64 {
        let mut done = 0;
        let mut retired = 0u64;
        while let Some(front) = self.inflight.front().copied() {
            if front.seq > seq {
                break;
            }
            let end = front.ring_offset + front.bytes;
            retired = retired.max(end);
            self.inflight.pop_front();
            done += 1;
        }
        if done > 0 {
            self.read = retired.min(self.write);
            self.fence.complete(seq);
        }
        done
    }

    pub fn inflight(&self) -> usize {
        self.inflight.len()
    }

    /// True once the engine has consumed everything written.
    pub fn drained(&self) -> bool {
        self.inflight.is_empty() && self.used() == 0
    }

    /// Did the last reservation insert a wrap pad?  Clears on read.
    pub fn took_wrap(&mut self) -> bool {
        let w = self.wrapped;
        self.wrapped = false;
        w
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_pads_instead_of_straddling() {
        let mut r = Ring::new(0x1000, 4096).unwrap();
        // Consume a batch so the read cursor is non-zero and the ring is
        // otherwise empty.
        let first = r.reserve(64).unwrap();
        let _ = r.submit(first, 64, 0).unwrap();
        r.complete_through(1);
        // Fill up to 32 bytes before the end, then ask for 64: that does not
        // fit contiguously, so the ring pads the tail and restarts at 0.
        let big = r.reserve(4000).unwrap();
        assert_eq!(big, 64);
        let before = r.write;
        assert_eq!(before, 4064);
        let off = r.reserve(64).unwrap();
        assert_eq!(off, 0, "a batch that does not fit wraps to offset 0");
        assert_eq!(r.write, before + 32 + 64);
        assert!(r.took_wrap());
    }

    #[test]
    fn fence_monotonic_and_completion() {
        let mut r = Ring::new(0, 8192).unwrap();
        let s1 = r.submit(0, 16, 0).unwrap();
        let s2 = r.submit(16, 16, 0).unwrap();
        assert_eq!((s1, s2), (1, 2));
        assert_eq!(r.fence().pending(), 2);
        r.complete_through(s2);
        assert_eq!(r.fence().completed, 2);
        assert!(r.fence().idle());
        assert!(r.inflight() == 0);
    }

    #[test]
    fn ring_full_is_bounded() {
        let mut r = Ring::new(0, 4096).unwrap();
        let _ = r.reserve(4000).unwrap();
        assert_eq!(r.reserve(200), Err(GpuError::RingFull));
    }

    #[test]
    fn partial_completion_retires_in_order() {
        let mut r = Ring::new(0, 8192).unwrap();
        let a = r.reserve(32).unwrap();
        let _ = r.submit(a, 32, 0).unwrap();
        let b = r.reserve(32).unwrap();
        let _ = r.submit(b, 32, 0).unwrap();
        assert_eq!(r.complete_through(1), 1);
        assert_eq!(r.inflight(), 1);
        assert_eq!(r.fence().completed, 1);
    }
}
