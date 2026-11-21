//! `/dev/ptmx` pseudo-terminals with a small line discipline.
//!
//! Each PTY owns two bounded byte queues: master->slave input (processed by
//! the line discipline) and slave->master output (slave writes plus echo).
//! Canonical mode, ECHO, ERASE, KILL and VEOF are implemented; the rest of the
//! termios flag matrix is stored verbatim but not interpreted.  Signals are
//! not delivered in this kernel build (the process/signal agent owns them),
//! so VINTR/VQUIT/VSUSP are discarded and only their echo is produced.
//!
//! `TCGETS/TCSETS/TCSETSW/TCSETSF`, `TIOCGWINSZ/TIOCSWINSZ`,
//! `TIOCGPGRP/TIOCSPGRP`, `TIOCGPTN/TIOCSPTLCK`, `TCFLSH` and `FIONREAD` are
//! handled.  I/O blocks with a bounded timeout (see `unix_socket` for the same
//! rule); non-blocking fds return `EAGAIN`.

use crate::linux;
use crate::sync::IrqSpinLock;
use alloc::boxed::Box;
use alloc::vec::Vec;

pub const MAX_PTYS: usize = 8;
pub const QUEUE: usize = 4096;
pub const LINE_MAX: usize = 1024;

pub const TCGETS: u32 = 0x5401;
pub const TCSETS: u32 = 0x5402;
pub const TCSETSW: u32 = 0x5403;
pub const TCSETSF: u32 = 0x5404;
pub const TCFLSH: u32 = 0x540B;
pub const TIOCGPGRP: u32 = 0x540F;
pub const TIOCSPGRP: u32 = 0x5410;
pub const TIOCGWINSZ: u32 = 0x5413;
pub const TIOCSWINSZ: u32 = 0x5414;
pub const FIONREAD: u32 = 0x541B;
pub const TIOCGPTN: u32 = 0x8004_5430;
pub const TIOCSPTLCK: u32 = 0x4004_5431;

const EAGAIN: i32 = -11;
const EIO: i32 = -5;
const EINVAL: i32 = -22;
const ENOTTY: i32 = -25;
const EFAULT: i32 = -14;

const ICRNL: u32 = 0x0100;
const IXON: u32 = 0x0400;
const OPOST: u32 = 0x0001;
const ONLCR: u32 = 0x0004;
const ISIG: u32 = 0x0001;
const ICANON: u32 = 0x0002;
const ECHO: u32 = 0x0008;
const ECHOE: u32 = 0x0010;
const ECHOK: u32 = 0x0020;
const IEXTEN: u32 = 0x8000;

const VINTR: usize = 0;
const VQUIT: usize = 1;
const VERASE: usize = 2;
const VKILL: usize = 3;
const VEOF: usize = 4;
const VSTART: usize = 8;
const VSTOP: usize = 9;
const VSUSP: usize = 10;
const VEOL: usize = 11;
const VWERASE: usize = 14;

struct Pty {
    used: bool,
    master_refs: u32,
    slave_refs: u32,
    locked: bool,
    /// Master->slave bytes not yet released by canonical processing.
    line: Vec<u8>,
    /// Bytes readable by the slave.
    ready: Vec<u8>,
    /// Bytes readable by the master (echo + slave writes).
    out: Vec<u8>,
    eof_pending: bool,
    termios: [u8; 36],
    winsize: [u8; 8],
    pgrp: u32,
    rwait_master: u32,
    rwait_slave: u32,
    wwait: u32,
}

static PTY_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut PTYS: [Option<Box<Pty>>; MAX_PTYS] = [const { None }; MAX_PTYS];

fn default_termios() -> [u8; 36] {
    let mut t = [0u8; 36];
    t[0..4].copy_from_slice(&(ICRNL | IXON).to_le_bytes()); // iflag
    t[4..8].copy_from_slice(&(OPOST | ONLCR).to_le_bytes()); // oflag
    t[8..12].copy_from_slice(&0xbfu32.to_le_bytes()); // cflag: B38400|CS8|CREAD
    t[12..16].copy_from_slice(&(ISIG | ICANON | ECHO | ECHOE | ECHOK | IEXTEN).to_le_bytes());
    t[16] = 0; // c_line
    t[17 + VINTR] = 3;
    t[17 + VQUIT] = 28;
    t[17 + VERASE] = 127;
    t[17 + VKILL] = 21;
    t[17 + VEOF] = 4;
    t[17 + VSTART] = 17;
    t[17 + VSTOP] = 19;
    t[17 + VSUSP] = 26;
    t[17 + VWERASE] = 23;
    t
}

fn new_pty() -> Box<Pty> {
    Box::new(Pty {
        used: true,
        master_refs: 1,
        slave_refs: 0,
        locked: true,
        line: Vec::new(),
        ready: Vec::new(),
        out: Vec::new(),
        eof_pending: false,
        termios: default_termios(),
        winsize: {
            let mut w = [0u8; 8];
            w[0..2].copy_from_slice(&80u16.to_le_bytes());
            w[2..4].copy_from_slice(&25u16.to_le_bytes());
            w
        },
        pgrp: 0,
        rwait_master: 0,
        rwait_slave: 0,
        wwait: 0,
    })
}

pub fn create_master() -> Option<u8> {
    let _g = PTY_LOCK.lock();
    for i in 0..MAX_PTYS {
        let free = match unsafe { &PTYS[i] } {
            None => true,
            Some(p) => !p.used,
        };
        if free {
            unsafe {
                PTYS[i] = Some(new_pty());
            }
            return Some(i as u8);
        }
    }
    // Reuse a slot whose master and slave are both closed.
    for i in 0..MAX_PTYS {
        let reusable = match unsafe { &PTYS[i] } {
            Some(p) => p.master_refs == 0 && p.slave_refs == 0,
            None => true,
        };
        if reusable {
            unsafe {
                PTYS[i] = Some(new_pty());
            }
            return Some(i as u8);
        }
    }
    None
}

pub fn exists(id: u8) -> bool {
    let _g = PTY_LOCK.lock();
    match unsafe { PTYS.get(id as usize) } {
        Some(Some(p)) => p.used,
        _ => false,
    }
}

pub fn open_slave(id: u8) -> bool {
    let _g = PTY_LOCK.lock();
    match unsafe { PTYS.get_mut(id as usize) } {
        Some(Some(p)) if p.used && p.master_refs > 0 && !p.locked => {
            p.slave_refs = p.slave_refs.saturating_add(1);
            true
        }
        _ => false,
    }
}

pub fn retain_master(id: u8) {
    let _g = PTY_LOCK.lock();
    if let Some(Some(p)) = unsafe { PTYS.get_mut(id as usize) } {
        if p.used {
            p.master_refs = p.master_refs.saturating_add(1);
        }
    }
}

pub fn retain_slave(id: u8) {
    let _g = PTY_LOCK.lock();
    if let Some(Some(p)) = unsafe { PTYS.get_mut(id as usize) } {
        if p.used {
            p.slave_refs = p.slave_refs.saturating_add(1);
        }
    }
}

pub fn release(id: u8, master: bool) {
    let mut wake = 0u32;
    {
        let _g = PTY_LOCK.lock();
        if let Some(Some(p)) = unsafe { PTYS.get_mut(id as usize) } {
            if master {
                p.master_refs = p.master_refs.saturating_sub(1);
            } else {
                p.slave_refs = p.slave_refs.saturating_sub(1);
            }
            if p.master_refs == 0 && p.slave_refs == 0 {
                p.used = false;
                p.line.clear();
                p.ready.clear();
                p.out.clear();
            } else {
                wake = if master { p.rwait_slave } else { p.rwait_master };
                p.rwait_master = 0;
                p.rwait_slave = 0;
            }
        }
    }
    if wake != 0 {
        unsafe {
            crate::sched::wake_task(wake);
        }
    }
}

fn push_out(p: &mut Pty, b: u8) {
    if p.out.len() >= QUEUE {
        return;
    }
    if b == b'\n' && (u32::from_le_bytes(p.termios[4..8].try_into().unwrap()) & OPOST != 0)
        && (u32::from_le_bytes(p.termios[4..8].try_into().unwrap()) & ONLCR != 0)
    {
        if p.out.len() + 2 <= QUEUE {
            p.out.push(b'\r');
            p.out.push(b'\n');
        }
        return;
    }
    p.out.push(b);
}

fn flush_line(p: &mut Pty, add_newline: bool) {
    if add_newline && p.ready.len() < QUEUE {
        p.ready.push(b'\n');
    }
    while !p.line.is_empty() && p.ready.len() < QUEUE {
        let b = p.line.remove(0);
        p.ready.push(b);
    }
    p.line.clear();
}

fn echo(p: &mut Pty, b: u8) {
    let lflag = u32::from_le_bytes(p.termios[12..16].try_into().unwrap());
    if lflag & ECHO != 0 {
        push_out(p, b);
    }
}

/// Master write: run the line discipline.  Returns the number consumed.
fn input_bytes(p: &mut Pty, data: &[u8]) -> usize {
    let iflag = u32::from_le_bytes(p.termios[0..4].try_into().unwrap());
    let lflag = u32::from_le_bytes(p.termios[12..16].try_into().unwrap());
    let canon = lflag & ICANON != 0;
    let mut used = 0usize;
    for &raw in data {
        let mut b = raw;
        if b == b'\r' && iflag & ICRNL != 0 {
            b = b'\n';
        }
        if lflag & ISIG != 0 {
            let mut cc = [0u8; 19];
            cc.copy_from_slice(&p.termios[17..36]);
            if b == cc[VINTR] || b == cc[VQUIT] || b == cc[VSUSP] {
                // No signal delivery in this build; echo ^C/^\ and drop.
                if lflag & ECHO != 0 {
                    push_out(p, b'^');
                    let tag = if b == cc[VINTR] { b'C' } else if b == cc[VQUIT] { b'\\' } else { b'Z' };
                    push_out(p, tag);
                }
                used += 1;
                continue;
            }
        }
        if canon {
            let mut cc = [0u8; 19];
            cc.copy_from_slice(&p.termios[17..36]);
            if b == cc[VERASE] {
                if !p.line.is_empty() {
                    p.line.pop();
                    if lflag & ECHOE != 0 {
                        push_out(p, 8);
                        push_out(p, b' ');
                        push_out(p, 8);
                    }
                }
                used += 1;
                continue;
            }
            if b == cc[VKILL] {
                p.line.clear();
                if lflag & ECHOK != 0 {
                    push_out(p, b'\n');
                }
                used += 1;
                continue;
            }
            if b == cc[VWERASE] && lflag & IEXTEN != 0 {
                while p.line.last() == Some(&b' ') {
                    p.line.pop();
                }
                while let Some(&last) = p.line.last() {
                    if last == b' ' {
                        break;
                    }
                    p.line.pop();
                }
                used += 1;
                continue;
            }
            if b == cc[VEOF] {
                if p.line.is_empty() {
                    p.eof_pending = true;
                } else {
                    let mut tmp: Vec<u8> = p.line.clone();
                    p.line.clear();
                    if p.ready.len() + tmp.len() + 1 <= QUEUE {
                        p.ready.append(&mut tmp);
                        if p.ready.len() < QUEUE {
                            p.ready.push(b'\n');
                        }
                    }
                }
                used += 1;
                continue;
            }
            let eol = cc[VEOL];
            if p.line.len() < LINE_MAX {
                p.line.push(b);
            }
            echo(p, b);
            if b == b'\n' || b == eol {
                flush_line(p, false);
            }
        } else {
            if p.ready.len() < QUEUE {
                p.ready.push(b);
            }
            echo(p, b);
        }
        used += 1;
    }
    used
}

#[derive(Clone, Copy)]
pub struct Readiness {
    pub readable: bool,
    pub writable: bool,
    pub hup: bool,
}

pub fn readiness(id: u8, master: bool) -> Option<Readiness> {
    let _g = PTY_LOCK.lock();
    let p = match unsafe { PTYS.get(id as usize) } {
        Some(Some(p)) if p.used => p,
        _ => return None,
    };
    if master {
        Some(Readiness {
            readable: !p.out.is_empty(),
            writable: p.master_refs > 0 && p.line.len() < LINE_MAX,
            hup: p.slave_refs == 0 && p.out.is_empty(),
        })
    } else {
        Some(Readiness {
            readable: !p.ready.is_empty() || p.eof_pending,
            writable: p.slave_refs > 0 && p.out.len() < QUEUE,
            hup: p.master_refs == 0 && p.ready.is_empty(),
        })
    }
}

fn take_ready(p: &mut Pty, out: &mut [u8]) -> Option<usize> {
    if p.ready.is_empty() {
        if p.eof_pending {
            p.eof_pending = false;
            return Some(0);
        }
        return None;
    }
    let n = out.len().min(p.ready.len());
    for i in 0..n {
        out[i] = p.ready[i];
    }
    p.ready.drain(..n);
    Some(n)
}

pub unsafe fn read(
    id: u8,
    master: bool,
    out: &mut [u8],
    pml4: u64,
    va: u64,
    nonblock: bool,
) -> i64 {
    let deadline = crate::pit::ticks() + 60_000;
    loop {
        let mut n: Option<usize> = None;
        let mut gone = false;
        let mut waiter = 0u32;
        {
            let _g = PTY_LOCK.lock();
            if let Some(Some(p)) = PTYS.get_mut(id as usize) {
                if p.used {
                    if master {
                        if p.out.is_empty() {
                            gone = p.slave_refs == 0;
                        } else {
                            let count = out.len().min(p.out.len());
                            for i in 0..count {
                                out[i] = p.out[i];
                            }
                            p.out.drain(..count);
                            n = Some(count);
                        }
                    } else {
                        n = take_ready(p, out);
                        gone = p.master_refs == 0;
                    }
                    if n.is_none() && !gone {
                        if master {
                            p.rwait_master = crate::sched::current_pid();
                            waiter = p.rwait_master;
                        } else {
                            p.rwait_slave = crate::sched::current_pid();
                            waiter = p.rwait_slave;
                        }
                    }
                } else {
                    gone = true;
                }
            } else {
                gone = true;
            }
        }
        if let Some(count) = n {
            if count == 0 {
                return 0;
            }
            if linux::write_user(pml4, va, &out[..count]).is_err() {
                return EFAULT as i64;
            }
            let _ = waiter;
            return count as i64;
        }
        if gone {
            return 0;
        }
        if nonblock {
            return EAGAIN as i64;
        }
        if crate::pit::ticks() >= deadline {
            return EAGAIN as i64;
        }
        linux::block_ticks(2);
    }
}

pub unsafe fn write(id: u8, master: bool, data: &[u8], nonblock: bool) -> i64 {
    let deadline = crate::pit::ticks() + 60_000;
    loop {
        let mut wake = 0u32;
        let mut full = false;
        let mut done = 0usize;
        {
            let _g = PTY_LOCK.lock();
            if let Some(Some(p)) = PTYS.get_mut(id as usize) {
                if !p.used {
                    return EIO as i64;
                }
                if master {
                    done = input_bytes(p, data);
                } else {
                    if p.out.len() + data.len() > QUEUE {
                        full = true;
                    } else {
                        for &b in data {
                            push_out(p, b);
                        }
                        done = data.len();
                    }
                }
                if done > 0 {
                    if master {
                        wake = p.rwait_slave;
                        p.rwait_slave = 0;
                    } else {
                        wake = p.rwait_master;
                        p.rwait_master = 0;
                    }
                }
            } else {
                return EIO as i64;
            }
        }
        if done > 0 {
            if wake != 0 {
                crate::sched::wake_task(wake);
            }
            return done as i64;
        }
        if !full {
            return EIO as i64;
        }
        if nonblock {
            return EAGAIN as i64;
        }
        if crate::pit::ticks() >= deadline {
            return EAGAIN as i64;
        }
        linux::block_ticks(2);
    }
}

pub unsafe fn readable_count(id: u8, master: bool) -> usize {
    let _g = PTY_LOCK.lock();
    match PTYS.get(id as usize) {
        Some(Some(p)) if p.used => {
            if master {
                p.out.len()
            } else {
                p.ready.len()
            }
        }
        _ => 0,
    }
}

/// ioctl on a PTY.  `pml4` is the caller's address space for user copies.
pub unsafe fn ioctl(
    id: u8,
    master: bool,
    cmd: u32,
    arg: u64,
    pml4: u64,
) -> Result<i64, i32> {
    let _g = PTY_LOCK.lock();
    let p = match PTYS.get_mut(id as usize) {
        Some(Some(p)) if p.used => p,
        _ => return Err(ENOTTY),
    };
    match cmd {
        TCGETS => {
            if arg == 0 {
                return Err(EFAULT);
            }
            linux::write_user(pml4, arg, &p.termios).map_err(|_| EFAULT)?;
            Ok(0)
        }
        TCSETS | TCSETSW | TCSETSF => {
            if arg == 0 {
                return Err(EFAULT);
            }
            let mut t = [0u8; 36];
            linux::copy_from_user(pml4, arg, &mut t).map_err(|_| EFAULT)?;
            p.termios = t;
            if cmd == TCSETSF {
                p.line.clear();
                p.ready.clear();
                p.eof_pending = false;
            }
            Ok(0)
        }
        TCFLSH => {
            match arg as i32 {
                0 => p.line.clear(),
                1 => p.out.clear(),
                2 => {
                    p.line.clear();
                    p.out.clear();
                }
                _ => return Err(EINVAL),
            }
            Ok(0)
        }
        TIOCGWINSZ => {
            if arg == 0 {
                return Err(EFAULT);
            }
            linux::write_user(pml4, arg, &p.winsize).map_err(|_| EFAULT)?;
            Ok(0)
        }
        TIOCSWINSZ => {
            if arg == 0 {
                return Err(EFAULT);
            }
            let mut w = [0u8; 8];
            linux::copy_from_user(pml4, arg, &mut w).map_err(|_| EFAULT)?;
            p.winsize = w;
            // SIGWINCH would be sent to p.pgrp here; signals are owned by
            // another agent in this build.
            Ok(0)
        }
        TIOCGPGRP => {
            if arg == 0 {
                return Err(EFAULT);
            }
            linux::write_user(pml4, arg, &p.pgrp.to_le_bytes()).map_err(|_| EFAULT)?;
            Ok(0)
        }
        TIOCSPGRP => {
            if arg == 0 {
                return Err(EFAULT);
            }
            let mut b = [0u8; 4];
            linux::copy_from_user(pml4, arg, &mut b).map_err(|_| EFAULT)?;
            p.pgrp = u32::from_le_bytes(b);
            Ok(0)
        }
        TIOCGPTN => {
            if !master {
                return Err(ENOTTY);
            }
            if arg == 0 {
                return Err(EFAULT);
            }
            let n = (id as u32).to_le_bytes();
            linux::write_user(pml4, arg, &n).map_err(|_| EFAULT)?;
            Ok(0)
        }
        TIOCSPTLCK => {
            if !master {
                return Err(ENOTTY);
            }
            if arg == 0 {
                return Err(EFAULT);
            }
            let mut b = [0u8; 4];
            linux::copy_from_user(pml4, arg, &mut b).map_err(|_| EFAULT)?;
            p.locked = i32::from_le_bytes(b) != 0;
            Ok(0)
        }
        FIONREAD => {
            if arg == 0 {
                return Err(EFAULT);
            }
            let n = if master { p.out.len() } else { p.ready.len() };
            let b = (n as i32).to_le_bytes();
            linux::write_user(pml4, arg, &b).map_err(|_| EFAULT)?;
            Ok(0)
        }
        _ => Err(ENOTTY),
    }
}
