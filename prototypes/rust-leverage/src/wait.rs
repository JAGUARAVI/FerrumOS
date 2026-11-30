//! An intrusive wait queue whose nodes are pinned and owned by the queue.
//!
//! `pty::read` and `unix_socket::recv` store a single `u32` waiter slot and
//! sleep in `block_ticks(2)` when it is occupied; only one task can block on a
//! PTY side or socket endpoint, and every other waiter pays a 2 ms poll.  A
//! pipe supports 64 waiters with a fixed array and falls back to polling
//! beyond that.
//!
//! An intrusive list removes the fixed bound.  The hard part in C is that a
//! node must not move while linked and must not be dropped while linked.  In
//! Rust, `Pin<Box<Waiter>>` gives the first, and moving the box into the queue
//! gives the second: the queue is the sole owner until it pops the node.
//! This is the same invariant Rust-for-Linux's `ListArc` encodes with a
//! refcounted intrusive node; here a non-refcounted pinned box is enough to
//! demonstrate it.

use core::cell::Cell;
use core::marker::PhantomPinned;
use core::pin::Pin;
use core::ptr::NonNull;

/// A boxed waiter is pinned: the queue's raw links remain valid even if the
/// surrounding code is moved.  The negative case:
///
/// ```compile_fail
/// use rust_leverage::wait::*;
/// let mut q = WaitQueue::new();
/// let w = Waiter::new(1);
/// q.enqueue(w);
/// // `w` was moved into the queue; it cannot be used or moved again.
/// drop(w); // use after move
/// ```
pub struct Waiter {
    id: u32,
    next: Cell<Option<NonNull<Waiter>>>,
    prev: Cell<Option<NonNull<Waiter>>>,
    queued: Cell<bool>,
    _pin: PhantomPinned,
}

impl Waiter {
    pub fn new(id: u32) -> Pin<Box<Self>> {
        Box::pin(Self {
            id,
            next: Cell::new(None),
            prev: Cell::new(None),
            queued: Cell::new(false),
            _pin: PhantomPinned,
        })
    }

    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn is_queued(&self) -> bool {
        self.queued.get()
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        // The queue owns every queued waiter and clears `queued` before it
        // drops the box, so a queued drop is an invariant violation.
        debug_assert!(!self.queued.get(), "waiter dropped while queued");
    }
}

#[derive(Default)]
pub struct WaitQueue {
    head: Option<NonNull<Waiter>>,
    tail: Option<NonNull<Waiter>>,
    len: usize,
}

impl WaitQueue {
    pub const fn new() -> Self {
        Self {
            head: None,
            tail: None,
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Append a waiter.  Takes ownership of the pinned box: the caller cannot
    /// drop or move it until the queue returns it from `pop_front`.
    pub fn enqueue(&mut self, waiter: Pin<Box<Waiter>>) -> bool {
        if waiter.queued.get() {
            return false;
        }
        let raw = unsafe { NonNull::new_unchecked(Box::into_raw(Pin::into_inner_unchecked(waiter))) };
        // SAFETY: `raw` points to the pinned boxed waiter, which the queue now
        // owns.  The links are only touched while `&mut self` is held.
        unsafe {
            (*raw.as_ptr()).queued.set(true);
            (*raw.as_ptr()).next.set(None);
            (*raw.as_ptr()).prev.set(self.tail);
        }
        if let Some(tail) = self.tail {
            // SAFETY: `tail` is a live node owned by this queue.
            unsafe { (*tail.as_ptr()).next.set(Some(raw)); }
        } else {
            self.head = Some(raw);
        }
        self.tail = Some(raw);
        self.len += 1;
        true
    }

    /// Pop the oldest waiter.  Ownership of the pinned box returns to the
    /// caller, which can wake the task and then drop it.
    pub fn pop_front(&mut self) -> Option<Pin<Box<Waiter>>> {
        let head = self.head?;
        // SAFETY: `head` is a live node owned by this queue; the queue is the
        // unique owner until the box is reconstructed below.
        unsafe {
            let next = (*head.as_ptr()).next.get();
            if let Some(next) = next {
                (*next.as_ptr()).prev.set(None);
            } else {
                self.tail = None;
            }
            self.head = next;
            (*head.as_ptr()).queued.set(false);
            (*head.as_ptr()).next.set(None);
            (*head.as_ptr()).prev.set(None);
            self.len -= 1;
            Some(Pin::new_unchecked(Box::from_raw(head.as_ptr())))
        }
    }

    /// Remove a waiter by id.  This is O(n) for the prototype; a real kernel
    /// queue would use the waiter's own links (the waiter knows its node).
    pub fn remove(&mut self, id: u32) -> Option<Pin<Box<Waiter>>> {
        let mut cur = self.head;
        while let Some(node) = cur {
            // SAFETY: every node reachable from head is live and owned.
            let next = unsafe { (*node.as_ptr()).next.get() };
            if unsafe { (*node.as_ptr()).id } == id {
                return self.unlink(node);
            }
            cur = next;
        }
        None
    }

    fn unlink(&mut self, node: NonNull<Waiter>) -> Option<Pin<Box<Waiter>>> {
        // SAFETY: `node` is live and owned by this queue; links are valid.
        unsafe {
            let prev = (*node.as_ptr()).prev.get();
            let next = (*node.as_ptr()).next.get();
            match prev {
                Some(p) => (*p.as_ptr()).next.set(next),
                None => self.head = next,
            }
            match next {
                Some(n) => (*n.as_ptr()).prev.set(prev),
                None => self.tail = prev,
            }
            (*node.as_ptr()).queued.set(false);
            (*node.as_ptr()).next.set(None);
            (*node.as_ptr()).prev.set(None);
            self.len -= 1;
            Some(Pin::new_unchecked(Box::from_raw(node.as_ptr())))
        }
    }
}

impl Drop for WaitQueue {
    fn drop(&mut self) {
        while self.pop_front().is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fifo_order_and_ownership() {
        let mut q = WaitQueue::new();
        for i in 0..100 {
            assert!(q.enqueue(Waiter::new(i)));
        }
        assert_eq!(q.len(), 100);
        for i in 0..100 {
            let w = q.pop_front().unwrap();
            assert_eq!(w.id(), i);
            assert!(!w.is_queued());
        }
        assert!(q.is_empty());
    }

    #[test]
    fn remove_middle_and_tail() {
        let mut q = WaitQueue::new();
        for i in 0..10 {
            q.enqueue(Waiter::new(i));
        }
        let w = q.remove(5).unwrap();
        assert_eq!(w.id(), 5);
        assert!(!w.is_queued());
        let w = q.remove(9).unwrap();
        assert_eq!(w.id(), 9);
        assert_eq!(q.len(), 8);
        let ids: Vec<u32> = core::iter::from_fn(|| q.pop_front()).map(|w| w.id()).collect();
        assert_eq!(ids, vec![0, 1, 2, 3, 4, 6, 7, 8]);
    }

    #[test]
    fn dropping_queue_frees_waiters() {
        let mut q = WaitQueue::new();
        for i in 0..8 {
            q.enqueue(Waiter::new(i));
        }
        drop(q);
    }
}
