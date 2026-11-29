//! Intrusive wait queues with pinned, queue-owned waiter nodes.
//!
//! FerrumOS historically kept a fixed array of task slots per pipe and a single
//! scalar "waiter pid" per PTY side and AF_UNIX endpoint.  That works, but the
//! single slot cannot represent two blocked readers, and the fallback is a
//! 2 ms `block_ticks` poll.  The pipe conversion to a bounded waiter array
//! already showed the latency win; this module generalises the mechanism
//! without a fixed bound.
//!
//! The hard invariant of an intrusive list is that a linked node must neither
//! move nor be dropped while it is reachable from the list head.  Here the
//! queue *owns* the node: [`WaitQueue::enqueue`] takes a `Pin<Box<Waiter>>`, so
//! the box cannot move, and the caller cannot drop it until a queue method
//! returns it.  Wakers never receive the node back; they pop it, copy the task
//! slot and drop the box after the queue lock is released.  The sleeping task
//! never touches the node again, which is what makes a wake/cancel race safe:
//! the waker either removes the node first (the canceller finds nothing) or the
//! canceller removes it first (the waker finds nothing).
//!
//! Registration protocol (mirrors `pipe::prepare_wait`): the readiness test,
//! the enqueue and `sched::prepare_sleep` all happen under the object lock.
//! A waker takes the same lock before changing the condition and draining the
//! queue, so it cannot observe a registered waiter before the task is marked
//! `TASK_SLEEPING`.  A signal wakes the task without draining the queue; the
//! waking syscall then calls the subsystem's cancel helper, which is the only
//! place an abandoned node is removed.
//!
//! Lock order: object lock -> `HEAP_LOCK` when a popped node is freed.  The
//! waker calls `sched::wake_task*` only after dropping the object lock, so the
//! scheduler's teardown order (scheduler -> object) is never reversed.

use alloc::boxed::Box;
use core::cell::Cell;
use core::marker::PhantomPinned;
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU32, Ordering};

/// Live waiter boxes.  Used by the boot-time self test to prove that every
/// pop/remove path frees the pinned node it took ownership of.
static WAITER_LIVE: AtomicU32 = AtomicU32::new(0);

/// A queued task slot.  Construction is only through [`Waiter::new`], which
/// returns the pinned box the queue requires.
pub struct Waiter {
    slot: u32,
    next: Cell<Option<NonNull<Waiter>>>,
    prev: Cell<Option<NonNull<Waiter>>>,
    queued: Cell<bool>,
    _pin: PhantomPinned,
}

impl Waiter {
    /// Allocate one pinned waiter for `slot`.  The allocation happens while
    /// the caller holds the object's IRQ-safe lock; it is a 32-byte slab
    /// allocation, not a page allocation, and the heap lock nests cleanly
    /// under the object locks.
    pub fn new(slot: u32) -> Pin<Box<Self>> {
        WAITER_LIVE.fetch_add(1, Ordering::Relaxed);
        Box::pin(Self {
            slot,
            next: Cell::new(None),
            prev: Cell::new(None),
            queued: Cell::new(false),
            _pin: PhantomPinned,
        })
    }

    pub fn slot(&self) -> u32 {
        self.slot
    }

    pub fn is_queued(&self) -> bool {
        self.queued.get()
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        // The queue clears this before it reconstructs the box.  A queued drop
        // would leave dangling links in the list.
        debug_assert!(!self.queued.get(), "waiter dropped while queued");
        WAITER_LIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A FIFO queue of pinned waiters.  The queue is not internally synchronised:
/// every user embeds it in an object protected by that subsystem's IRQ-safe
/// lock, which is also what makes the condition test and the enqueue atomic.
#[derive(Default)]
pub struct WaitQueue {
    head: Option<NonNull<Waiter>>,
    tail: Option<NonNull<Waiter>>,
    len: usize,
}

/// A bounded batch of task slots to wake after the object lock is released.
/// A data path usually drains one waiter; a close path loops over batches
/// until the queue is empty.  Collecting first preserves the lock order.
pub const WAKE_CHUNK: usize = 32;

pub struct WakeList {
    slots: [u32; WAKE_CHUNK],
    len: usize,
}

impl WakeList {
    pub const fn new() -> Self {
        Self {
            slots: [0; WAKE_CHUNK],
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn is_full(&self) -> bool {
        self.len == self.slots.len()
    }

    pub fn clear(&mut self) {
        self.len = 0;
    }

    /// Append a task slot.  Public so an object can mix queue waits with a
    /// legacy scalar waiter during the A/B measurement window.
    pub fn push(&mut self, slot: u32) {
        if self.len < self.slots.len() {
            self.slots[self.len] = slot;
            self.len += 1;
        }
    }

    /// Data-path wake: the caller holds neither the object lock nor the
    /// scheduler lock.
    pub fn wake_now(&mut self) {
        for &slot in &self.slots[..self.len] {
            crate::sched::wake_task_slot(slot);
        }
        self.len = 0;
    }

    /// Teardown wake: a close may run underneath the scheduler lock, so only
    /// mark the task and let the scheduler drain the mark at its next safe
    /// point.
    pub fn wake_deferred(&mut self) {
        for &slot in &self.slots[..self.len] {
            crate::sched::defer_wake(slot);
        }
        self.len = 0;
    }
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

    /// Append a waiter.  Takes ownership of the pinned box; the caller cannot
    /// drop or move it until a queue method returns it.  Waiter constructors
    /// always start unqueued, so `false` is only a defence against a future
    /// double-enqueue bug.
    pub fn enqueue(&mut self, waiter: Pin<Box<Waiter>>) -> bool {
        if waiter.queued.get() {
            return false;
        }
        // SAFETY: the box is pinned, so the address is stable for as long as
        // the queue owns it.  `into_inner_unchecked` is sound because the
        // resulting box is never moved out of its allocation: every path
        // reconstructs the `Pin` before dropping.
        let raw = unsafe {
            NonNull::new_unchecked(Box::into_raw(Pin::into_inner_unchecked(waiter)))
        };
        // SAFETY: `raw` is a live allocation owned by this queue; links are
        // only touched while `&mut self` is held.
        unsafe {
            (*raw.as_ptr()).queued.set(true);
            (*raw.as_ptr()).next.set(None);
            (*raw.as_ptr()).prev.set(self.tail);
        }
        match self.tail {
            Some(tail) => unsafe {
                // SAFETY: `tail` is a live node owned by this queue.
                (*tail.as_ptr()).next.set(Some(raw));
            },
            None => self.head = Some(raw),
        }
        self.tail = Some(raw);
        self.len += 1;
        true
    }

    /// Pop the oldest waiter and return ownership of its pinned node.  The
    /// caller copies `slot()` and drops the box.
    pub fn pop_front(&mut self) -> Option<Pin<Box<Waiter>>> {
        let head = self.head?;
        // SAFETY: `head` is a live node owned by this queue; the queue is the
        // unique owner until the box is reconstructed below.
        unsafe {
            let next = (*head.as_ptr()).next.get();
            match next {
                Some(next) => (*next.as_ptr()).prev.set(None),
                None => self.tail = None,
            }
            self.head = next;
            (*head.as_ptr()).queued.set(false);
            (*head.as_ptr()).next.set(None);
            (*head.as_ptr()).prev.set(None);
            self.len -= 1;
            Some(Pin::new_unchecked(Box::from_raw(head.as_ptr())))
        }
    }

    /// Pop the oldest waiter and return its task slot, dropping the node.
    pub fn pop_slot(&mut self) -> Option<u32> {
        self.pop_front().map(|w| w.slot())
    }

    /// Remove every waiter with this task slot.  A task is registered on
    /// several queues (epoll) and can legitimately have more than one node in
    /// the same queue when the caller watched two descriptors that name the
    /// same object; cancellation removes all of them.  O(n) because a queue
    /// holds one node per blocked syscall, not per process.
    pub fn remove_slot(&mut self, slot: u32) -> bool {
        let mut removed = false;
        let mut cur = self.head;
        while let Some(node) = cur {
            // SAFETY: every node reachable from head is live and owned.
            let next = unsafe { (*node.as_ptr()).next.get() };
            if unsafe { (*node.as_ptr()).slot } == slot {
                self.unlink(node);
                removed = true;
            }
            cur = next;
        }
        removed
    }

    /// Drain the whole queue into an unbounded vector.  Teardown paths use
    /// this when an object owns more waiters than one `WakeList` batch and
    /// must not leave a node behind before the object is freed.
    pub fn drain_slots(&mut self, out: &mut alloc::vec::Vec<u32>) -> usize {
        let mut n = 0;
        while let Some(slot) = self.pop_slot() {
            out.push(slot);
            n += 1;
        }
        n
    }

    /// Pop up to the free space in `out`; returns how many were appended.
    /// The nodes are freed here, under the object lock, before the caller
    /// releases it and wakes the collected slots.
    pub fn drain_into(&mut self, out: &mut WakeList) -> usize {
        let mut n = 0;
        while out.len < out.slots.len() {
            let Some(slot) = self.pop_slot() else { break };
            out.push(slot);
            n += 1;
        }
        n
    }

    fn unlink(&mut self, node: NonNull<Waiter>) -> Pin<Box<Waiter>> {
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
            Pin::new_unchecked(Box::from_raw(node.as_ptr()))
        }
    }
}

impl Drop for WaitQueue {
    fn drop(&mut self) {
        // Closing the last reference wakes every waiter before the object is
        // destroyed; this is a defensive cleanup for a future path that
        // forgets.  A dropped queue frees its nodes rather than leaving them
        // linked to a freed object.
        while self.pop_front().is_some() {}
    }
}

/// Boot-time self test for the queue mechanics that do not need a real
/// scheduler: FIFO order, middle removal, duplicate-slot removal, drop of a
/// non-empty queue, and waiter accounting.  Returns the number of failures and
/// prints one line per check.  Slots are fake high ids; the queue test never
/// wakes them.
pub fn selftest() -> usize {
    let mut failures = 0usize;
    let base = WAITER_LIVE.load(Ordering::Relaxed);
    let mut check = |ok: bool, name: &str| {
        if ok {
            crate::kprintln!("WAITQ-OK {}", name);
        } else {
            crate::kprintln!("WAITQ-FAIL {}", name);
            failures += 1;
        }
    };

    // FIFO order and ownership transfer.
    let mut q = WaitQueue::new();
    for i in 0..100u32 {
        q.enqueue(Waiter::new(0x8000_0000 + i));
    }
    check(q.len() == 100, "enqueue-100");
    let mut fifo = true;
    for i in 0..100u32 {
        match q.pop_slot() {
            Some(slot) if slot == 0x8000_0000 + i => {}
            _ => fifo = false,
        }
    }
    check(fifo && q.is_empty(), "fifo-order");
    check(WAITER_LIVE.load(Ordering::Relaxed) == base, "pop-frees");

    // Remove middle, head and tail by task slot.
    let mut q = WaitQueue::new();
    for i in 0..10u32 {
        q.enqueue(Waiter::new(i));
    }
    check(q.remove_slot(5), "remove-middle");
    check(q.remove_slot(0), "remove-head");
    check(q.remove_slot(9), "remove-tail");
    check(!q.remove_slot(5), "remove-absent");
    let expect = [1u32, 2, 3, 4, 6, 7, 8];
    let mut order = true;
    for want in expect {
        if q.pop_slot() != Some(want) {
            order = false;
        }
    }
    check(order && q.is_empty(), "remove-order");

    // Duplicate task slots (epoll can watch two descriptors naming the same
    // object) are all removed by one cancel.
    let mut q = WaitQueue::new();
    q.enqueue(Waiter::new(0x42));
    q.enqueue(Waiter::new(0x43));
    q.enqueue(Waiter::new(0x42));
    check(q.len() == 3 && q.remove_slot(0x42) && q.len() == 1, "duplicate-slot");
    check(q.pop_slot() == Some(0x43) && q.is_empty(), "duplicate-remaining");

    // Draining a non-empty queue through Drop must free every box.
    {
        let mut q = WaitQueue::new();
        for i in 0..40u32 {
            q.enqueue(Waiter::new(0x9000_0000 + i));
        }
        check(q.len() == 40, "drop-pending");
    }
    check(WAITER_LIVE.load(Ordering::Relaxed) == base, "drop-frees");

    // Batch drain: 70 waiters cross the 32-slot chunk boundary.
    let mut q = WaitQueue::new();
    for i in 0..70u32 {
        q.enqueue(Waiter::new(i));
    }
    let mut batch = WakeList::new();
    let mut got = 0usize;
    loop {
        let n = q.drain_into(&mut batch);
        got += n;
        batch.clear();
        if n == 0 {
            break;
        }
    }
    check(got == 70 && q.is_empty(), "drain-batches");
    check(WAITER_LIVE.load(Ordering::Relaxed) == base, "drain-frees");
    failures
}
