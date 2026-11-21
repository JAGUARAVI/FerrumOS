//! Anonymous pipes for user-space IPC (GUI terminal captures child output).

use crate::sync::IrqSpinLock;

pub const MAX_PIPES: usize = 16;
pub const PIPE_SIZE: usize = 4096;

pub const FD_NONE: u8 = 0;
pub const FD_FILE: u8 = 1;
pub const FD_PIPE_READ: u8 = 2;
pub const FD_PIPE_WRITE: u8 = 3;

#[repr(C)]
struct Pipe {
    used: bool,
    head: u16,
    tail: u16,
    count: u16,
    readers: u8,
    writers: u8,
    _pad: u8,
    buf: [u8; PIPE_SIZE],
}

impl Pipe {
    const fn new() -> Self {
        Pipe {
            used: false,
            head: 0,
            tail: 0,
            count: 0,
            readers: 0,
            writers: 0,
            _pad: 0,
            buf: [0; PIPE_SIZE],
        }
    }
}

static PIPE_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut PIPES: [Pipe; MAX_PIPES] = [const { Pipe::new() }; MAX_PIPES];

pub fn create() -> Option<u8> {
    let _g = PIPE_LOCK.lock();
    unsafe {
        for i in 0..MAX_PIPES {
            if !PIPES[i].used {
                PIPES[i] = Pipe::new();
                PIPES[i].used = true;
                return Some(i as u8);
            }
        }
    }
    None
}

pub fn open_read(id: u8) {
    let _g = PIPE_LOCK.lock();
    unsafe {
        if (id as usize) < MAX_PIPES && PIPES[id as usize].used {
            PIPES[id as usize].readers = PIPES[id as usize].readers.saturating_add(1);
        }
    }
}

pub fn open_write(id: u8) {
    let _g = PIPE_LOCK.lock();
    unsafe {
        if (id as usize) < MAX_PIPES && PIPES[id as usize].used {
            PIPES[id as usize].writers = PIPES[id as usize].writers.saturating_add(1);
        }
    }
}

pub fn close_read(id: u8) {
    let _g = PIPE_LOCK.lock();
    unsafe {
        if (id as usize) < MAX_PIPES && PIPES[id as usize].used {
            let p = &mut PIPES[id as usize];
            p.readers = p.readers.saturating_sub(1);
            if p.readers == 0 && p.writers == 0 {
                p.used = false;
            }
        }
    }
}

pub fn close_write(id: u8) {
    let _g = PIPE_LOCK.lock();
    unsafe {
        if (id as usize) < MAX_PIPES && PIPES[id as usize].used {
            let p = &mut PIPES[id as usize];
            p.writers = p.writers.saturating_sub(1);
            if p.readers == 0 && p.writers == 0 {
                p.used = false;
            }
        }
    }
}

pub fn write(id: u8, data: &[u8]) -> usize {
    let _g = PIPE_LOCK.lock();
    unsafe {
        let Some(p) = PIPES.get_mut(id as usize) else { return 0 };
        if !p.used {
            return 0;
        }
        let mut n = 0;
        while n < data.len() && (p.count as usize) < PIPE_SIZE {
            p.buf[p.head as usize] = data[n];
            p.head = ((p.head as usize + 1) % PIPE_SIZE) as u16;
            p.count += 1;
            n += 1;
        }
        n
    }
}

/// Some(n) with n bytes, or Some(0) at EOF; None means "would block".
pub fn read(id: u8, out: &mut [u8]) -> Option<usize> {
    let _g = PIPE_LOCK.lock();
    unsafe {
        let Some(p) = PIPES.get_mut(id as usize) else { return Some(0) };
        if !p.used {
            return Some(0);
        }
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
}

pub fn writable(id: u8) -> bool {
    let _g = PIPE_LOCK.lock();
    unsafe {
        (id as usize) < MAX_PIPES && PIPES[id as usize].used && (PIPES[id as usize].count as usize) < PIPE_SIZE
    }
}

pub fn stats() -> (usize, usize) {
    let _g = PIPE_LOCK.lock();
    unsafe {
        let used = PIPES.iter().filter(|p| p.used).count();
        let bytes: usize = PIPES.iter().map(|p| p.count as usize).sum();
        (used, bytes)
    }
}
