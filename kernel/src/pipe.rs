//! Anonymous pipes for user-space IPC (GUI terminal captures child output).
//!
//! The 16 pipe rings used to live in `.bss` (64 KiB).  They are now allocated
//! on the heap when a pipe is created, which keeps the kernel image below the
//! 4 MiB Linux low window while preserving the same bounded capacity.

use crate::sched;
use crate::sync::IrqSpinLock;
use alloc::boxed::Box;

pub const MAX_PIPES: usize = 4096;
pub const PIPE_SIZE: usize = 4096;
/// Bounded number of blocked readers and of blocked writers per pipe.  The
/// arrays live inside the heap-allocated `Pipe`, so a user cannot grow kernel
/// memory by piling waiters on a pipe; a task beyond the bound falls back to
/// the timed poll path instead of sleeping untracked.
///
/// The old value of 8 was low enough that a thread pool of a real browser
/// could not all block on one pipe: the 9th waiter fell back to the timed
/// `block_ticks` poll, which costs a 1-2 tick wakeup and repeated readiness
/// checks.  64 costs 512 bytes per allocated pipe (the 64 KiB buffer
/// dominates), so a fully populated 4096-pipe table grows by 2 MiB only when
/// those pipes and waiters actually exist.  `WAIT_NOROOM` remains the bound.
pub const MAX_WAITERS: usize = 64;

/// Result of an atomic "check readiness and register waiter" operation.
pub const WAIT_READY: u8 = 0;
pub const WAIT_SLEEPING: u8 = 1;
pub const WAIT_NOROOM: u8 = 2;

pub const FD_NONE: u8 = 0;
pub const FD_FILE: u8 = 1;
pub const FD_PIPE_READ: u8 = 2;
pub const FD_PIPE_WRITE: u8 = 3;
// `net::FD_SOCKET` is 4.  Linux IPC kinds start above it so the native ABI's
// on-disk/pipe/socket handling is untouched.
pub const FD_UNIX: u8 = 5;
pub const FD_MEMFD: u8 = 6;
pub const FD_PTY_MASTER: u8 = 7;
pub const FD_PTY_SLAVE: u8 = 8;
/// Synthetic devtmpfs character device; `pipe` holds the devfs table id.
pub const FD_DEV: u8 = 13;
/// Linux pidfd process handle; `pipe` is the pidfd table slot.
pub const FD_PIDFD: u8 = 14;
/// Linux signalfd; `pipe` is the signalfd table slot.
pub const FD_SIGNALFD: u8 = 15;
/// PRIME/dma-buf descriptor exported from a GEM object; `pipe` is the GEM slot.
pub const FD_DMABUF: u8 = 0x12;
pub const FD_INOTIFY: u8 = 12;

/// Per-fd flags stored in `sched::Fd::flags`.
pub const FF_NONBLOCK: u8 = 1;
pub const FF_CLOEXEC: u8 = 2;

struct Pipe {
    used: bool,
    head: u16,
    tail: u16,
    count: u16,
    readers: u8,
    writers: u8,
    /// Task slot + 1, 0 is empty.  A slot is only ever blocked in one syscall,
    /// but the same task may legitimately wait on the read side of one pipe
    /// and the write side of another.
    read_waiters: [u32; MAX_WAITERS],
    write_waiters: [u32; MAX_WAITERS],
    buf: [u8; PIPE_SIZE],
}

impl Pipe {
    fn new() -> Box<Pipe> {
        Box::new(Pipe {
            used: true,
            head: 0,
            tail: 0,
            count: 0,
            readers: 0,
            writers: 0,
            read_waiters: [0; MAX_WAITERS],
            write_waiters: [0; MAX_WAITERS],
            buf: [0; PIPE_SIZE],
        })
    }
}

/// Bounded set of task slots to wake after releasing `PIPE_LOCK`.  Waking a
/// task takes the scheduler lock, while task teardown holds the scheduler lock
/// and then closes descriptors (which takes `PIPE_LOCK`); collecting first and
/// waking after the pipe lock is dropped keeps that order one-way.
struct WakeList {
    slots: [u32; 2 * MAX_WAITERS],
    len: usize,
}

impl WakeList {
    const fn new() -> Self {
        WakeList {
            slots: [0; 2 * MAX_WAITERS],
            len: 0,
        }
    }

    fn push(&mut self, slot: u32) {
        if self.len < self.slots.len() {
            self.slots[self.len] = slot;
            self.len += 1;
        }
    }

    /// Data-path wake: the caller does not hold the scheduler lock.
    fn wake_now(&self) {
        for &slot in &self.slots[..self.len] {
            sched::wake_task_slot(slot);
        }
    }

    /// Teardown wake: a close can run underneath the scheduler lock from
    /// `kill`/`kill_threads`, so only mark the task and let the scheduler drain
    /// the mark at its next safe point.
    fn wake_deferred(&self) {
        for &slot in &self.slots[..self.len] {
            sched::defer_wake(slot);
        }
    }
}

fn waiter_add(waiters: &mut [u32; MAX_WAITERS], slot: u32) -> bool {
    let tag = slot.wrapping_add(1);
    if tag == 0 {
        return false;
    }
    for w in waiters.iter() {
        if *w == tag {
            return true;
        }
    }
    for w in waiters.iter_mut() {
        if *w == 0 {
            *w = tag;
            return true;
        }
    }
    false
}

fn waiter_remove(waiters: &mut [u32; MAX_WAITERS], slot: u32) {
    let tag = slot.wrapping_add(1);
    for w in waiters.iter_mut() {
        if *w == tag {
            *w = 0;
            return;
        }
    }
}

fn take_waiters(waiters: &mut [u32; MAX_WAITERS], out: &mut WakeList) {
    for w in waiters.iter_mut() {
        if *w != 0 {
            out.push(*w - 1);
            *w = 0;
        }
    }
}

static PIPE_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut PIPES: [Option<Box<Pipe>>; MAX_PIPES] = [const { None }; MAX_PIPES];

fn get_mut(id: u16) -> Option<&'static mut Pipe> {
    unsafe {
        PIPES
            .get_mut(id as usize)
            .and_then(|slot| slot.as_mut())
            .map(|b| b.as_mut())
    }
}

pub fn create() -> Option<u16> {
    let _g = PIPE_LOCK.lock();
    for i in 0..MAX_PIPES {
        if unsafe { PIPES[i].is_none() } {
            unsafe {
                PIPES[i] = Some(Pipe::new());
            }
            return Some(i as u16);
        }
    }
    None
}

pub fn open_read(id: u16) {
    let _g = PIPE_LOCK.lock();
    if let Some(p) = get_mut(id) {
        p.readers = p.readers.saturating_add(1);
    }
}

pub fn open_write(id: u16) {
    let _g = PIPE_LOCK.lock();
    if let Some(p) = get_mut(id) {
        p.writers = p.writers.saturating_add(1);
    }
}

fn close_common(id: u16, read: bool) {
    let mut wakes = WakeList::new();
    {
        let _g = PIPE_LOCK.lock();
        if let Some(p) = get_mut(id) {
            if read {
                p.readers = p.readers.saturating_sub(1);
                if p.readers == 0 {
                    // Writers now see EPIPE/SIGPIPE, including ones already
                    // asleep on a full ring.
                    take_waiters(&mut p.write_waiters, &mut wakes);
                }
            } else {
                p.writers = p.writers.saturating_sub(1);
                if p.writers == 0 {
                    // Readers now see EOF, including ones already asleep on
                    // an empty ring.
                    take_waiters(&mut p.read_waiters, &mut wakes);
                }
            }
            if p.readers == 0 && p.writers == 0 {
                // Destroying the pipe wakes both sides: nobody can make
                // progress afterwards.
                take_waiters(&mut p.read_waiters, &mut wakes);
                take_waiters(&mut p.write_waiters, &mut wakes);
                unsafe {
                    PIPES[id as usize] = None;
                }
            }
        }
    }
    wakes.wake_deferred();
}

pub fn close_read(id: u16) {
    close_common(id, true);
}

pub fn close_write(id: u16) {
    close_common(id, false);
}

/// Copy `data` into the ring, wrapping at the 4 KiB boundary.  The caller
/// holds `PIPE_LOCK`; both edges move in one bounded `copy_from_slice` per
/// contiguous run instead of one byte per iteration.
fn ring_write(p: &mut Pipe, data: &[u8]) -> usize {
    let space = PIPE_SIZE - p.count as usize;
    let n = data.len().min(space);
    if n == 0 {
        return 0;
    }
    let head = p.head as usize;
    let first = n.min(PIPE_SIZE - head);
    p.buf[head..head + first].copy_from_slice(&data[..first]);
    let rest = n - first;
    if rest > 0 {
        p.buf[..rest].copy_from_slice(&data[first..first + rest]);
    }
    p.head = ((head + n) & (PIPE_SIZE - 1)) as u16;
    p.count += n as u16;
    n
}

/// Copy up to `out.len()` bytes out of the ring, wrapping at the boundary.
fn ring_read(p: &mut Pipe, out: &mut [u8]) -> usize {
    let n = out.len().min(p.count as usize);
    if n == 0 {
        return 0;
    }
    let tail = p.tail as usize;
    let first = n.min(PIPE_SIZE - tail);
    out[..first].copy_from_slice(&p.buf[tail..tail + first]);
    let rest = n - first;
    if rest > 0 {
        out[first..first + rest].copy_from_slice(&p.buf[..rest]);
    }
    p.tail = ((tail + n) & (PIPE_SIZE - 1)) as u16;
    p.count -= n as u16;
    n
}

pub fn write(id: u16, data: &[u8]) -> usize {
    let mut wakes = WakeList::new();
    let n;
    {
        let _g = PIPE_LOCK.lock();
        let Some(p) = get_mut(id) else { return 0 };
        n = ring_write(p, data);
        if n > 0 {
            take_waiters(&mut p.read_waiters, &mut wakes);
        }
    }
    wakes.wake_now();
    n
}

/// Some(n) with n bytes, or Some(0) at EOF; None means "would block".
pub fn read(id: u16, out: &mut [u8]) -> Option<usize> {
    let mut wakes = WakeList::new();
    let ret;
    {
        let _g = PIPE_LOCK.lock();
        let Some(p) = get_mut(id) else { return Some(0) };
        if p.count == 0 {
            return if p.writers == 0 { Some(0) } else { None };
        }
        let n = ring_read(p, out);
        ret = Some(n);
        if n > 0 {
            take_waiters(&mut p.write_waiters, &mut wakes);
        }
    }
    wakes.wake_now();
    ret
}

pub fn writable(id: u16) -> bool {
    let _g = PIPE_LOCK.lock();
    get_mut(id).map(|p| (p.count as usize) < PIPE_SIZE).unwrap_or(false)
}

/// Readable now or at EOF (no writers).  Used by poll and by the blocking
/// read loop.
pub fn readable(id: u16) -> bool {
    let _g = PIPE_LOCK.lock();
    get_mut(id)
        .map(|p| p.count > 0 || p.writers == 0)
        .unwrap_or(true)
}

/// True when the read end is at EOF (empty and every writer gone).
pub fn is_eof(id: u16) -> bool {
    let _g = PIPE_LOCK.lock();
    get_mut(id)
        .map(|p| p.count == 0 && p.writers == 0)
        .unwrap_or(true)
}

pub fn has_writers(id: u16) -> bool {
    let _g = PIPE_LOCK.lock();
    get_mut(id).map(|p| p.writers > 0).unwrap_or(false)
}

pub fn has_readers(id: u16) -> bool {
    let _g = PIPE_LOCK.lock();
    get_mut(id).map(|p| p.readers > 0).unwrap_or(false)
}

/// Atomically test readiness and register `slot` as a waiter.  The caller
/// must call this before sleeping; because the test and the registration
/// happen under the same lock as `read`/`write`/`close`, a wakeup cannot be
/// lost between "pipe is empty" and "task is on the queue".  On
/// `WAIT_SLEEPING` the current task is already marked sleeping with `deadline`
/// as its timeout, so the caller only has to call `schedule()`.
///
/// `WAIT_READY` means the condition is already satisfied (data, space, EOF or
/// EPIPE) and the caller must retry without sleeping.  `WAIT_NOROOM` means the
/// bounded queue is full; the caller must use a timed retry, never sleep
/// untracked.
pub fn prepare_wait(id: u16, read: bool, slot: u32, deadline: u64) -> u8 {
    let _g = PIPE_LOCK.lock();
    let Some(p) = get_mut(id) else {
        // Missing pipe: read sees EOF, write sees EPIPE.
        return WAIT_READY;
    };
    let ready = if read {
        p.count > 0 || p.writers == 0
    } else {
        (p.count as usize) < PIPE_SIZE || p.readers == 0
    };
    if ready {
        return WAIT_READY;
    }
    let waiters = if read {
        &mut p.read_waiters
    } else {
        &mut p.write_waiters
    };
    if !waiter_add(waiters, slot) {
        return WAIT_NOROOM;
    }
    // Publish the sleeping state while the pipe lock is still held.  A waker
    // that observes the registration is therefore guaranteed to see SLEEPING
    // and cannot lose the wakeup to a later state store.
    unsafe { sched::prepare_sleep(deadline) };
    WAIT_SLEEPING
}

/// Remove a waiter that timed out or was woken by a signal.  A normal data
/// wake already removed the entry; this is a no-op then.
pub fn cancel_wait(id: u16, read: bool, slot: u32) {
    let _g = PIPE_LOCK.lock();
    if let Some(p) = get_mut(id) {
        if read {
            waiter_remove(&mut p.read_waiters, slot);
        } else {
            waiter_remove(&mut p.write_waiters, slot);
        }
    }
}

/// One pipe endpoint watched by an epoll object.  `want` is the caller's
/// readiness mask for that direction (POLLIN on a read end, POLLOUT on a
/// write end); HUP is always reported by `pipe::readiness`, so it always
/// wakes.
#[derive(Clone, Copy)]
pub struct Watch {
    pub id: u16,
    pub read: bool,
    pub want: bool,
}

/// Atomically test every watched pipe and register `slot` on all of them, so
/// an epoll wait over pipes can sleep until data/space/EOF instead of polling
/// a 2 ms timer.  The test, registration and `sched::prepare_sleep` all happen
/// under `PIPE_LOCK`, which the writer/reader/close paths also take before
/// collecting waiters: a wakeup cannot be lost between the test and the sleep.
///
/// Returns `WAIT_READY` when any watch is already satisfied, `WAIT_SLEEPING`
/// when the caller must call `schedule()` and then `cancel_wait` each id, and
/// `WAIT_NOROOM` when a bounded waiter array is full (the caller must fall
/// back to a timed retry, never sleep untracked).
pub fn arm_pipes(watches: &[Watch], slot: u32, deadline: u64) -> u8 {
    let _g = PIPE_LOCK.lock();
    for w in watches {
        let ready = match get_mut(w.id) {
            None => true,
            Some(p) if w.read => (w.want && p.count > 0) || p.writers == 0,
            Some(p) => w.want && (p.count as usize) < PIPE_SIZE,
        };
        if ready {
            return WAIT_READY;
        }
    }
    let mut added = 0usize;
    for w in watches {
        let Some(p) = get_mut(w.id) else {
            // Cannot happen under the same lock as the readiness pass, but
            // never leave a partial registration behind if it does.
            for prev in &watches[..added] {
                let Some(q) = get_mut(prev.id) else { continue };
                if prev.read {
                    waiter_remove(&mut q.read_waiters, slot);
                } else {
                    waiter_remove(&mut q.write_waiters, slot);
                }
            }
            return WAIT_READY;
        };
        let list = if w.read {
            &mut p.read_waiters
        } else {
            &mut p.write_waiters
        };
        if !waiter_add(list, slot) {
            for prev in &watches[..added] {
                let Some(q) = get_mut(prev.id) else { continue };
                if prev.read {
                    waiter_remove(&mut q.read_waiters, slot);
                } else {
                    waiter_remove(&mut q.write_waiters, slot);
                }
            }
            return WAIT_NOROOM;
        }
        added += 1;
    }
    // Publish SLEEPING while the wait-queue lock is still held.
    unsafe { sched::prepare_sleep(deadline) };
    WAIT_SLEEPING
}

/// Drop every waiter registration owned by a task that is exiting.  Called on
/// every teardown path next to `linux::futex_forget_task`.
pub fn forget_task(slot: u32) {
    let _g = PIPE_LOCK.lock();
    for i in 0..MAX_PIPES {
        if let Some(p) = get_mut(i as u16) {
            waiter_remove(&mut p.read_waiters, slot);
            waiter_remove(&mut p.write_waiters, slot);
        }
    }
}

/// (blocked readers, blocked writers) across live pipes; diagnostics only.
pub fn waiter_stats() -> (usize, usize) {
    let _g = PIPE_LOCK.lock();
    let mut r = 0;
    let mut w = 0;
    for i in 0..MAX_PIPES {
        if let Some(p) = get_mut(i as u16) {
            r += p.read_waiters.iter().filter(|&&x| x != 0).count();
            w += p.write_waiters.iter().filter(|&&x| x != 0).count();
        }
    }
    (r, w)
}

pub fn pending(id: u16) -> usize {
    let _g = PIPE_LOCK.lock();
    get_mut(id).map(|p| p.count as usize).unwrap_or(0)
}

pub fn stats() -> (usize, usize) {
    let _g = PIPE_LOCK.lock();
    let mut used = 0;
    let mut bytes = 0;
    for slot in unsafe { PIPES.iter() } {
        if let Some(p) = slot {
            used += 1;
            bytes += p.count as usize;
        }
    }
    (used, bytes)
}
