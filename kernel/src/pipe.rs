//! Anonymous pipes for user-space IPC (GUI terminal captures child output).
//!
//! The 16 pipe rings used to live in `.bss` (64 KiB).  They are now allocated
//! on the heap when a pipe is created, which keeps the kernel image below the
//! 4 MiB Linux low window while preserving the same bounded capacity.

use crate::sync::IrqSpinLock;
use alloc::boxed::Box;

pub const MAX_PIPES: usize = 16;
pub const PIPE_SIZE: usize = 4096;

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
            buf: [0; PIPE_SIZE],
        })
    }
}

static PIPE_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut PIPES: [Option<Box<Pipe>>; MAX_PIPES] = [const { None }; MAX_PIPES];

fn get_mut(id: u8) -> Option<&'static mut Pipe> {
    unsafe {
        PIPES
            .get_mut(id as usize)
            .and_then(|slot| slot.as_mut())
            .map(|b| b.as_mut())
    }
}

pub fn create() -> Option<u8> {
    let _g = PIPE_LOCK.lock();
    for i in 0..MAX_PIPES {
        if unsafe { PIPES[i].is_none() } {
            unsafe {
                PIPES[i] = Some(Pipe::new());
            }
            return Some(i as u8);
        }
    }
    None
}

pub fn open_read(id: u8) {
    let _g = PIPE_LOCK.lock();
    if let Some(p) = get_mut(id) {
        p.readers = p.readers.saturating_add(1);
    }
}

pub fn open_write(id: u8) {
    let _g = PIPE_LOCK.lock();
    if let Some(p) = get_mut(id) {
        p.writers = p.writers.saturating_add(1);
    }
}

fn close_common(id: u8, read: bool) {
    let _g = PIPE_LOCK.lock();
    if let Some(p) = get_mut(id) {
        if read {
            p.readers = p.readers.saturating_sub(1);
        } else {
            p.writers = p.writers.saturating_sub(1);
        }
        if p.readers == 0 && p.writers == 0 {
            unsafe {
                PIPES[id as usize] = None;
            }
        }
    }
}

pub fn close_read(id: u8) {
    close_common(id, true);
}

pub fn close_write(id: u8) {
    close_common(id, false);
}

pub fn write(id: u8, data: &[u8]) -> usize {
    let _g = PIPE_LOCK.lock();
    let Some(p) = get_mut(id) else { return 0 };
    let mut n = 0;
    while n < data.len() && (p.count as usize) < PIPE_SIZE {
        p.buf[p.head as usize] = data[n];
        p.head = ((p.head as usize + 1) % PIPE_SIZE) as u16;
        p.count += 1;
        n += 1;
    }
    n
}

/// Some(n) with n bytes, or Some(0) at EOF; None means "would block".
pub fn read(id: u8, out: &mut [u8]) -> Option<usize> {
    let _g = PIPE_LOCK.lock();
    let Some(p) = get_mut(id) else { return Some(0) };
    if p.count == 0 {
        return if p.writers == 0 { Some(0) } else { None };
    }
    let mut n = 0;
    while n < out.len() && p.count > 0 {
        out[n] = p.buf[p.tail as usize];
        p.tail = ((p.tail as usize + 1) % PIPE_SIZE) as u16;
        p.count -= 1;
        n += 1;
    }
    Some(n)
}

pub fn writable(id: u8) -> bool {
    let _g = PIPE_LOCK.lock();
    get_mut(id).map(|p| (p.count as usize) < PIPE_SIZE).unwrap_or(false)
}

/// Readable now or at EOF (no writers).  Used by poll and by the blocking
/// read loop.
pub fn readable(id: u8) -> bool {
    let _g = PIPE_LOCK.lock();
    get_mut(id)
        .map(|p| p.count > 0 || p.writers == 0)
        .unwrap_or(true)
}

/// True when the read end is at EOF (empty and every writer gone).
pub fn is_eof(id: u8) -> bool {
    let _g = PIPE_LOCK.lock();
    get_mut(id)
        .map(|p| p.count == 0 && p.writers == 0)
        .unwrap_or(true)
}

pub fn has_writers(id: u8) -> bool {
    let _g = PIPE_LOCK.lock();
    get_mut(id).map(|p| p.writers > 0).unwrap_or(false)
}

pub fn has_readers(id: u8) -> bool {
    let _g = PIPE_LOCK.lock();
    get_mut(id).map(|p| p.readers > 0).unwrap_or(false)
}

pub fn pending(id: u8) -> usize {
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
