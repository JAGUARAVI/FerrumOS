//! `/dev/ptmx` pseudo-terminals with a line discipline and job control.
//!
//! Each PTY owns two bounded byte queues: master->slave input (processed by
//! the line discipline) and slave->master output (slave writes plus echo).
//! Canonical mode, ECHO, ERASE, KILL and VEOF are implemented; the rest of the
//! termios flag matrix is stored verbatim but not interpreted.
//!
//! Job control (M1): a PTY can be the controlling terminal of exactly one
//! session.  The foreground process group is stored per PTY and initialised
//! from the acquiring session leader's process group.  ISIG characters are
//! delivered to the foreground group (INTR -> SIGINT, QUIT -> SIGQUIT,
//! SUSP -> SIGTSTP with IEXTEN), `TIOCSWINSZ` reports SIGWINCH, background
//! reads/writes are gated by SIGTTIN/SIGTTOU, and closing the master hangs the
//! slave up (SIGHUP + SIGCONT to the foreground group, EIO afterwards).
//!
//! Signal delivery is deliberately deferred until after `PTY_LOCK` is dropped:
//! the scheduler and the signal path take their own locks, and descriptor
//! teardown (which may already hold `SCHED_LOCK`) only queues a hangup event
//! that `linux::drain_pty_events` consumes at the next safe point.
//!
//! `TCGETS/TCSETS/TCSETSW/TCSETSF`, `TIOCGWINSZ/TIOCSWINSZ`,
//! `TIOCGPGRP/TIOCSPGRP`, `TIOCSCTTY/TIOCNOTTY`, `TIOCGPTN/TIOCSPTLCK`,
//! `TCFLSH` and `FIONREAD` are handled.  I/O blocks with a bounded timeout
//! (see `unix_socket` for the same rule); non-blocking fds return `EAGAIN`.

use crate::cpu;
use crate::linux;
use crate::sched;
use crate::sync::IrqSpinLock;
use crate::waitq::{Waiter, WaitQueue, WakeList};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Result of an atomic test-and-register: the condition is ready, or the
/// caller is registered and marked sleeping.
pub const WAIT_READY: u8 = 0;
pub const WAIT_SLEEPING: u8 = 1;
pub const WAIT_NOROOM: u8 = 2;

/// Pinned wait-queue path for blocking PTY reads/writes.  The legacy
/// single-waiter + `block_ticks(2)` path is selectable only for the matched
/// before/after benchmark; the default is the queue.
static PTY_WAITQ: AtomicBool = AtomicBool::new(true);

pub fn waitq_enabled() -> bool {
    PTY_WAITQ.load(Ordering::Relaxed)
}

pub fn set_waitq(on: bool) {
    PTY_WAITQ.store(on, Ordering::Relaxed);
}

pub const MAX_PTYS: usize = 256;
pub const QUEUE: usize = 4096;
pub const LINE_MAX: usize = 1024;

pub const TCGETS: u32 = 0x5401;
pub const TCSETS: u32 = 0x5402;
pub const TCSETSW: u32 = 0x5403;
pub const TCSETSF: u32 = 0x5404;
pub const TCFLSH: u32 = 0x540B;
pub const TIOCSCTTY: u32 = 0x540E;
pub const TIOCGPGRP: u32 = 0x540F;
pub const TIOCSPGRP: u32 = 0x5410;
pub const TIOCGWINSZ: u32 = 0x5413;
pub const TIOCSWINSZ: u32 = 0x5414;
pub const FIONREAD: u32 = 0x541B;
pub const TIOCNOTTY: u32 = 0x5422;
pub const TIOCGPTN: u32 = 0x8004_5430;
pub const TIOCSPTLCK: u32 = 0x4004_5431;
pub const TIOCPKT: u32 = 0x5420;

/// `TIOCPKT` status bytes: the first byte of every master read in packet
/// mode.  0 means ordinary data follows; the other bits are asynchronous
/// terminal events (VTE and xterm read these to track ^S/^Q and flushes).
const TIOCPKT_DATA: u8 = 0;
const TIOCPKT_FLUSHREAD: u8 = 1;
const TIOCPKT_FLUSHWRITE: u8 = 2;
const TIOCPKT_STOP: u8 = 4;
const TIOCPKT_START: u8 = 8;
const TIOCPKT_IOCTL: u8 = 64;

const EAGAIN: i32 = -11;
const EIO: i32 = -5;
const EINTR: i32 = -4;
const EINVAL: i32 = -22;
const ENOTTY: i32 = -25;
const EPERM: i32 = -1;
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
const TOSTOP: u32 = 0x0100;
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

/// Caller identity used by job-control ioctls.  Filled in by `sys_ioctl` from
/// the current Linux thread group.
#[derive(Clone, Copy)]
pub struct Caller {
    pub sid: u32,
    pub pgrp: u32,
    pub leader: bool,
}

/// A bounded batch of (target process group, signal) pairs produced while the
/// PTY lock was held.  The caller sends them after unlocking.
struct Actions {
    n: usize,
    entries: [(u32, u8); 4],
}

impl Actions {
    fn new() -> Self {
        Actions {
            n: 0,
            entries: [(0, 0); 4],
        }
    }

    fn push(&mut self, target: u32, sig: u8) {
        if target == 0 || self.n >= self.entries.len() {
            return;
        }
        self.entries[self.n] = (target, sig);
        self.n += 1;
    }

    fn send(&self) {
        for &(target, sig) in self.entries[..self.n].iter() {
            linux::signal_pgrp(target, sig as u64);
        }
    }
}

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
    /// Session that owns this terminal (0 = not a controlling terminal).
    sid: u32,
    /// Foreground process group of the session (0 = none).
    fg_pgrp: u32,
    /// Set by a master close or session-leader exit; slave reads then fail
    /// with EIO once queued input is drained.
    hung_up: bool,
    /// `TIOCPKT` packet mode.  While set, every master read is prefixed with
    /// a status byte: 0 (`TIOCPKT_DATA`) for normal output, or one of the
    /// `TIOCPKT_FLUSH*`/`STOP`/`START`/`IOCTL` event bits.  Terminal
    /// emulators (VTE, xterm, tmux) set this to observe ^S/^Q and flushes.
    packets: bool,
    /// Pending packet-mode event bytes, delivered before queued output.
    pkt_events: Vec<u8>,
    /// Legacy single-waiter slots, used only when the runtime A/B switch is
    /// in `legacy` mode.  The queue path leaves these zero.
    rwait_master: u32,
    rwait_slave: u32,
    wwait: u32,
    /// Pinned intrusive queues: master reads, slave reads and slave writes.
    /// Master writes only feed the line discipline and never block.
    read_master: WaitQueue,
    read_slave: WaitQueue,
    write_slave: WaitQueue,
}

#[derive(Clone, Copy)]
struct Hangup {
    pgrp: u32,
    sid: u32,
}

static PTY_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut PTYS: [Option<Box<Pty>>; MAX_PTYS] = [const { None }; MAX_PTYS];
/// One deferred hangup per PTY slot; drained by `linux::drain_pty_events`.
static mut HANGUPS: [Option<Hangup>; MAX_PTYS] = [const { None }; MAX_PTYS];
/// Number of occupied `HANGUPS` slots.  Lets the syscall-return path skip the
/// PTY lock entirely while no hangup is pending.
static HANGUP_COUNT: AtomicU32 = AtomicU32::new(0);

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
        sid: 0,
        fg_pgrp: 0,
        hung_up: false,
        packets: false,
        pkt_events: Vec::new(),
        rwait_master: 0,
        rwait_slave: 0,
        wwait: 0,
        read_master: WaitQueue::new(),
        read_slave: WaitQueue::new(),
        write_slave: WaitQueue::new(),
    })
}

pub fn create_master() -> Option<u16> {
    let _g = PTY_LOCK.lock();
    for i in 0..MAX_PTYS {
        let free = match unsafe { &PTYS[i] } {
            None => true,
            Some(p) => !p.used,
        };
        if free {
            unsafe {
                PTYS[i] = Some(new_pty());
                if HANGUPS[i].take().is_some() {
                    HANGUP_COUNT.fetch_sub(1, Ordering::Relaxed);
                }
            }
            return Some(i as u16);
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
                if HANGUPS[i].take().is_some() {
                    HANGUP_COUNT.fetch_sub(1, Ordering::Relaxed);
                }
            }
            return Some(i as u16);
        }
    }
    None
}

pub fn exists(id: u16) -> bool {
    let _g = PTY_LOCK.lock();
    match unsafe { PTYS.get(id as usize) } {
        Some(Some(p)) => p.used,
        _ => false,
    }
}

pub fn open_slave(id: u16) -> bool {
    let _g = PTY_LOCK.lock();
    match unsafe { PTYS.get_mut(id as usize) } {
        Some(Some(p)) if p.used && p.master_refs > 0 && !p.locked && !p.hung_up => {
            p.slave_refs = p.slave_refs.saturating_add(1);
            true
        }
        _ => false,
    }
}

pub fn retain_master(id: u16) {
    let _g = PTY_LOCK.lock();
    if let Some(Some(p)) = unsafe { PTYS.get_mut(id as usize) } {
        if p.used {
            p.master_refs = p.master_refs.saturating_add(1);
        }
    }
}

pub fn retain_slave(id: u16) {
    let _g = PTY_LOCK.lock();
    if let Some(Some(p)) = unsafe { PTYS.get_mut(id as usize) } {
        if p.used {
            p.slave_refs = p.slave_refs.saturating_add(1);
        }
    }
}

/// Queue a hangup for a PTY that lost its master / session leader.  Must be
/// called with `PTY_LOCK` held.
fn queue_hangup_locked(id: u16, pgrp: u32, sid: u32) {
    if (id as usize) < MAX_PTYS {
        unsafe {
            if HANGUPS[id as usize].is_none() {
                HANGUP_COUNT.fetch_add(1, Ordering::Relaxed);
            }
            HANGUPS[id as usize] = Some(Hangup { pgrp, sid });
        }
    }
}

/// Clear this PTY's controlling-terminal association without hanging it up.
/// Must be called with `PTY_LOCK` held.
fn clear_session_locked(p: &mut Pty) {
    p.sid = 0;
    p.fg_pgrp = 0;
}

/// True while at least one deferred hangup needs signalling.  Lock-free so
/// the per-syscall drain is cheap when no terminal is closing.
pub fn hangup_pending() -> bool {
    HANGUP_COUNT.load(Ordering::Relaxed) != 0
}

/// Take one deferred hangup event.  Called by the Linux layer outside all
/// spinlocks; the returned `(pgrp, sid)` identifies the foreground group and
/// the session leader fallback.
pub fn drain_hangup() -> Option<(u32, u32)> {
    if !hangup_pending() {
        return None;
    }
    let _g = PTY_LOCK.lock();
    for i in 0..MAX_PTYS {
        if let Some(h) = unsafe { HANGUPS[i].take() } {
            HANGUP_COUNT.fetch_sub(1, Ordering::Relaxed);
            return Some((h.pgrp, h.sid));
        }
    }
    // Defensive: the counter can only be ahead if an event was overwritten
    // and later cleared; resynchronise rather than spinning forever.
    HANGUP_COUNT.store(0, Ordering::Relaxed);
    None
}

/// `(master pid, slave pid)` wake work is deferred because `release` can be
/// reached from descriptor teardown while `SCHED_LOCK` is held.
pub fn release(id: u16, master: bool) {
    let mut first = true;
    loop {
        let mut wakes = WakeList::new();
        let mut more;
        {
            let _g = PTY_LOCK.lock();
            let Some(Some(p)) = (unsafe { PTYS.get_mut(id as usize) }) else { return };
            if first {
                if master {
                    p.master_refs = p.master_refs.saturating_sub(1);
                } else {
                    p.slave_refs = p.slave_refs.saturating_sub(1);
                }
                if master && p.master_refs == 0 {
                    // Closing the last master hangs the terminal up.  Any
                    // session that had it as its controlling terminal loses
                    // it and gets SIGHUP/SIGCONT to the foreground group.
                    let old_fg = p.fg_pgrp;
                    let old_sid = p.sid;
                    p.hung_up = true;
                    clear_session_locked(p);
                    if old_sid != 0 {
                        queue_hangup_locked(id, old_fg, old_sid);
                    }
                }
                if p.master_refs == 0 && p.slave_refs == 0 {
                    p.used = false;
                    p.line.clear();
                    p.ready.clear();
                    p.out.clear();
                    p.sid = 0;
                    p.fg_pgrp = 0;
                    p.hung_up = false;
                }
                first = false;
            }
            // Every close changes a readiness condition on at least one side
            // (EOF/EIO or writer space); waking all three queues is simpler
            // and each woken task re-tests before it sleeps.
            more = drain_all(p, &mut wakes);
        }
        // Never take SCHED_LOCK here: this path may already be under it.
        wakes.wake_deferred();
        if !more {
            break;
        }
    }
}

/// Hang up the controlling terminal of `sid` because its session leader is
/// exiting.  Returns true when a terminal was found.
pub fn hangup_for_session(sid: u32) -> bool {
    if sid == 0 {
        return false;
    }
    let mut found = false;
    let mut wakes = WakeList::new();
    let mut more = false;
    {
        let _g = PTY_LOCK.lock();
        for i in 0..MAX_PTYS {
            let (old_fg, old_sid) = match unsafe { PTYS.get_mut(i) } {
                Some(Some(p)) if p.used && p.sid == sid => (p.fg_pgrp, p.sid),
                _ => continue,
            };
            if let Some(Some(p)) = unsafe { PTYS.get_mut(i) } {
                p.hung_up = true;
                clear_session_locked(p);
                more |= drain_all(p, &mut wakes);
            }
            queue_hangup_locked(i as u16, old_fg, old_sid);
            found = true;
        }
    }
    wakes.wake_deferred();
    // Rare: more than one wake batch across the matched terminals.  The state
    // is already hung up, so no new waiter can register; drain the remainder
    // in batches after dropping the lock (the lock order rule).
    while more {
        let mut rest = WakeList::new();
        let mut left = false;
        {
            let _g = PTY_LOCK.lock();
            for i in 0..MAX_PTYS {
                if let Some(Some(p)) = unsafe { PTYS.get_mut(i) } {
                    if p.hung_up {
                        p.read_master.drain_into(&mut rest);
                        p.read_slave.drain_into(&mut rest);
                        p.write_slave.drain_into(&mut rest);
                        for leg in [&mut p.rwait_master, &mut p.rwait_slave, &mut p.wwait] {
                            if *leg != 0 {
                                if rest.is_full() {
                                    left = true;
                                } else {
                                    rest.push(*leg);
                                    *leg = 0;
                                }
                            }
                        }
                        left |= !p.read_master.is_empty()
                            || !p.read_slave.is_empty()
                            || !p.write_slave.is_empty();
                    }
                }
            }
        }
        if rest.is_empty() && !left {
            break;
        }
        rest.wake_deferred();
        more = left;
    }
    found
}

/// Find the controlling terminal of a session.  `None` when the session has
/// none (or the slave side has gone away).
pub fn session_ctty(sid: u32) -> Option<(u16, u32)> {
    if sid == 0 {
        return None;
    }
    let _g = PTY_LOCK.lock();
    for i in 0..MAX_PTYS {
        if let Some(Some(p)) = unsafe { PTYS.get(i) } {
            if p.used && p.sid == sid && p.master_refs > 0 && !p.hung_up {
                return Some((i as u16, p.fg_pgrp));
            }
        }
    }
    None
}

/// Make `id` the controlling terminal of `sid`, with `pgrp` in the
/// foreground.  Fails when another session already owns it.
pub fn set_ctty(id: u16, sid: u32, pgrp: u32) -> bool {
    if sid == 0 {
        return false;
    }
    let _g = PTY_LOCK.lock();
    // A session owns at most one controlling terminal; acquiring a new one
    // detaches the old association.
    for i in 0..MAX_PTYS {
        if i != id as usize {
            if let Some(Some(p)) = unsafe { PTYS.get_mut(i) } {
                if p.used && p.sid == sid {
                    clear_session_locked(p);
                }
            }
        }
    }
    match unsafe { PTYS.get_mut(id as usize) } {
        Some(Some(p)) if p.used && !p.hung_up && (p.sid == 0 || p.sid == sid) => {
            p.sid = sid;
            p.fg_pgrp = pgrp;
            true
        }
        _ => false,
    }
}

/// Release a session's controlling terminal (TIOCNOTTY).  Returns the former
/// foreground group and session, or `None` if this PTY was not its terminal.
pub fn release_ctty(id: u16, sid: u32) -> Option<(u32, u32)> {
    let _g = PTY_LOCK.lock();
    match unsafe { PTYS.get_mut(id as usize) } {
        Some(Some(p)) if p.used && sid != 0 && p.sid == sid => {
            let old = (p.fg_pgrp, p.sid);
            clear_session_locked(p);
            Some(old)
        }
        _ => None,
    }
}

/// Foreground job information for the background-I/O gate.
pub fn job_info(id: u16) -> Option<(u32, u32)> {
    let _g = PTY_LOCK.lock();
    match unsafe { PTYS.get(id as usize) } {
        Some(Some(p)) if p.used => Some((p.sid, p.fg_pgrp)),
        _ => None,
    }
}

pub fn tostop(id: u16) -> bool {
    let _g = PTY_LOCK.lock();
    match unsafe { PTYS.get(id as usize) } {
        Some(Some(p)) if p.used => {
            u32::from_le_bytes(p.termios[12..16].try_into().unwrap()) & TOSTOP != 0
        }
        _ => false,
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

/// Bulk slave-to-master output.  Non-newline runs are copied with
/// `extend_from_slice`; an ONLCR newline still expands to CRLF with the same
/// "drop it when only one byte fits" rule as `push_out`.
fn push_out_slice(p: &mut Pty, data: &[u8]) {
    let oflag = u32::from_le_bytes(p.termios[4..8].try_into().unwrap());
    if oflag & OPOST == 0 {
        let room = QUEUE.saturating_sub(p.out.len());
        p.out.extend_from_slice(&data[..data.len().min(room)]);
        return;
    }
    let onlcr = oflag & ONLCR != 0;
    let mut start = 0usize;
    while start < data.len() {
        if p.out.len() >= QUEUE {
            return;
        }
        if onlcr {
            match data[start..].iter().position(|&b| b == b'\n') {
                Some(rel) => {
                    let end = start + rel;
                    let room = QUEUE.saturating_sub(p.out.len());
                    let run = (end - start).min(room);
                    p.out.extend_from_slice(&data[start..start + run]);
                    if run < end - start || p.out.len() >= QUEUE {
                        return;
                    }
                    if p.out.len() + 2 <= QUEUE {
                        p.out.push(b'\r');
                        p.out.push(b'\n');
                    }
                    start = end + 1;
                }
                None => {
                    let room = QUEUE.saturating_sub(p.out.len());
                    let n = (data.len() - start).min(room);
                    p.out.extend_from_slice(&data[start..start + n]);
                    return;
                }
            }
        } else {
            let room = QUEUE.saturating_sub(p.out.len());
            let n = (data.len() - start).min(room);
            p.out.extend_from_slice(&data[start..start + n]);
            return;
        }
    }
}

fn flush_line(p: &mut Pty, add_newline: bool) {
    if add_newline && p.ready.len() < QUEUE {
        p.ready.push(b'\n');
    }
    let room = QUEUE.saturating_sub(p.ready.len());
    let n = room.min(p.line.len());
    p.ready.extend_from_slice(&p.line[..n]);
    p.line.clear();
}

fn echo(p: &mut Pty, b: u8) {
    let lflag = u32::from_le_bytes(p.termios[12..16].try_into().unwrap());
    if lflag & ECHO != 0 {
        push_out(p, b);
    }
}

fn signal_target(p: &Pty) -> u32 {
    if p.fg_pgrp != 0 {
        p.fg_pgrp
    } else {
        p.sid
    }
}

/// Master write: run the line discipline.  Returns the number consumed and
/// appends ISIG-generated signals to `actions` for delivery after unlocking.
fn input_bytes(p: &mut Pty, data: &[u8], actions: &mut Actions) -> usize {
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
            let tag = if b == cc[VINTR] {
                Some((linux::SIGINT, b'C'))
            } else if b == cc[VQUIT] {
                Some((linux::SIGQUIT, b'\\'))
            } else if b == cc[VSUSP] && lflag & IEXTEN != 0 {
                Some((linux::SIGTSTP, b'Z'))
            } else {
                None
            };
            if let Some((sig, tag)) = tag {
                if lflag & ECHO != 0 {
                    push_out(p, b'^');
                    push_out(p, tag);
                }
                actions.push(signal_target(p), sig as u8);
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

pub fn readiness(id: u16, master: bool) -> Option<Readiness> {
    let _g = PTY_LOCK.lock();
    let p = match unsafe { PTYS.get(id as usize) } {
        Some(Some(p)) if p.used => p,
        _ => return None,
    };
    if master {
        Some(Readiness {
            readable: !p.out.is_empty(),
            writable: p.master_refs > 0 && p.line.len() < LINE_MAX && !p.hung_up,
            hup: p.hung_up || (p.slave_refs == 0 && p.out.is_empty()),
        })
    } else {
        Some(Readiness {
            readable: !p.ready.is_empty() || p.eof_pending || p.hung_up,
            writable: p.slave_refs > 0 && p.out.len() < QUEUE && !p.hung_up,
            hup: p.master_refs == 0 || p.hung_up,
        })
    }
}

fn read_ready(p: &Pty, master: bool) -> bool {
    if master {
        !p.pkt_events.is_empty() || !p.out.is_empty() || p.slave_refs == 0 || p.hung_up
    } else {
        !p.ready.is_empty() || p.eof_pending || p.master_refs == 0 || p.hung_up
    }
}

fn write_ready(p: &Pty, master: bool, len: usize) -> bool {
    if master {
        // Master input enters the line discipline and never blocks; a full
        // line/ready buffer drops bytes exactly as before.
        true
    } else {
        p.master_refs == 0 || p.hung_up || p.out.len() + len <= QUEUE
    }
}

/// Drain every waiter (queue and legacy scalar) into `out`; returns true when
/// more queue nodes remain and the caller must loop after unlocking.
fn drain_all(p: &mut Pty, out: &mut WakeList) -> bool {
    p.read_master.drain_into(out);
    p.read_slave.drain_into(out);
    p.write_slave.drain_into(out);
    let mut legacy_left = false;
    if p.rwait_master != 0 {
        if out.is_full() {
            legacy_left = true;
        } else {
            out.push(p.rwait_master);
            p.rwait_master = 0;
        }
    }
    if p.rwait_slave != 0 {
        if out.is_full() {
            legacy_left = true;
        } else {
            out.push(p.rwait_slave);
            p.rwait_slave = 0;
        }
    }
    if p.wwait != 0 {
        if out.is_full() {
            legacy_left = true;
        } else {
            out.push(p.wwait);
            p.wwait = 0;
        }
    }
    legacy_left
        || !p.read_master.is_empty()
        || !p.read_slave.is_empty()
        || !p.write_slave.is_empty()
}

fn wait_queue(p: &mut Pty, master: bool, read: bool) -> &mut WaitQueue {
    if read {
        if master {
            &mut p.read_master
        } else {
            &mut p.read_slave
        }
    } else {
        // Only the slave side can block on a write.
        &mut p.write_slave
    }
}

/// Atomically test readiness and enqueue the current task.  The caller holds
/// no PTY lock; on `WAIT_SLEEPING` the task is already marked sleeping and the
/// caller only has to `schedule()` and then `cancel_wait`.
pub fn prepare_wait(
    id: u16,
    master: bool,
    read: bool,
    len: usize,
    slot: u32,
    deadline: u64,
) -> u8 {
    let _g = PTY_LOCK.lock();
    let Some(Some(p)) = (unsafe { PTYS.get_mut(id as usize) }) else {
        return WAIT_READY;
    };
    if !p.used {
        return WAIT_READY;
    }
    let ready = if read {
        read_ready(p, master)
    } else {
        write_ready(p, master, len)
    };
    if ready {
        return WAIT_READY;
    }
    let q = wait_queue(p, master, read);
    if !q.enqueue(Waiter::new(slot)) {
        return WAIT_NOROOM;
    }
    // The readiness test and the enqueue are under the same lock as the read
    // and write paths; publish SLEEPING before releasing it.
    unsafe { sched::prepare_sleep(deadline) };
    WAIT_SLEEPING
}

/// Remove a timed-out or signal-woken registration.  A data wake already
/// removed (and freed) it, so this is usually a no-op.
pub fn cancel_wait(id: u16, master: bool, read: bool, slot: u32) {
    let _g = PTY_LOCK.lock();
    if let Some(Some(p)) = unsafe { PTYS.get_mut(id as usize) } {
        wait_queue(p, master, read).remove_slot(slot);
    }
}

/// (blocked master readers, slave readers, slave writers); diagnostics only.
pub fn waiter_stats() -> (usize, usize, usize) {
    let _g = PTY_LOCK.lock();
    let mut m = 0;
    let mut s = 0;
    let mut w = 0;
    for i in 0..MAX_PTYS {
        if let Some(Some(p)) = unsafe { PTYS.get(i) } {
            if p.used {
                m += p.read_master.len();
                s += p.read_slave.len();
                w += p.write_slave.len();
            }
        }
    }
    (m, s, w)
}

/// Drop every registration owned by an exiting task.  Called by
/// `pipe::forget_task`, which the scheduler invokes on every teardown path.
pub fn forget_task(slot: u32) {
    let _g = PTY_LOCK.lock();
    for i in 0..MAX_PTYS {
        if let Some(Some(p)) = unsafe { PTYS.get_mut(i) } {
            p.read_master.remove_slot(slot);
            p.read_slave.remove_slot(slot);
            p.write_slave.remove_slot(slot);
        }
    }
}

/// One PTY endpoint watched by epoll/poll.  A terminal fd is bidirectional,
/// so the two directions are independent bits rather than a single `read`
/// flag like `pipe::Watch`.
#[derive(Clone, Copy)]
pub struct Watch {
    pub id: u16,
    pub master: bool,
    pub want_read: bool,
    pub want_write: bool,
}

/// Atomically test every watched PTY and register the task on all of them.
/// `WAIT_READY` means at least one watched direction is already satisfied;
/// `WAIT_SLEEPING` means the caller must `schedule()` and then
/// `cancel_watches`.
pub fn arm_watches(watches: &[Watch], slot: u32, deadline: u64) -> u8 {
    let _g = PTY_LOCK.lock();
    for w in watches {
        let Some(Some(p)) = (unsafe { PTYS.get(w.id as usize) }) else {
            return WAIT_READY;
        };
        if !p.used {
            return WAIT_READY;
        }
        if (w.want_read && read_ready(p, w.master))
            || (w.want_write && write_ready(p, w.master, 1))
        {
            return WAIT_READY;
        }
    }
    let mut armed = 0usize;
    for w in watches {
        let Some(Some(p)) = (unsafe { PTYS.get_mut(w.id as usize) }) else {
            for prev in &watches[..armed] {
                cancel_watch_locked(prev, slot);
            }
            return WAIT_READY;
        };
        if w.want_read && !wait_queue(p, w.master, true).enqueue(Waiter::new(slot)) {
            for prev in &watches[..armed] {
                cancel_watch_locked(prev, slot);
            }
            return WAIT_NOROOM;
        }
        if w.want_write && !wait_queue(p, w.master, false).enqueue(Waiter::new(slot)) {
            if w.want_read {
                wait_queue(p, w.master, true).remove_slot(slot);
            }
            for prev in &watches[..armed] {
                cancel_watch_locked(prev, slot);
            }
            return WAIT_NOROOM;
        }
        armed += 1;
    }
    unsafe { sched::prepare_sleep(deadline) };
    WAIT_SLEEPING
}

fn cancel_watch_locked(w: &Watch, slot: u32) {
    if let Some(Some(p)) = (unsafe { PTYS.get_mut(w.id as usize) }) {
        if w.want_read {
            wait_queue(p, w.master, true).remove_slot(slot);
        }
        if w.want_write {
            wait_queue(p, w.master, false).remove_slot(slot);
        }
    }
}

/// Cancel every registration made by `arm_watches`.
pub fn cancel_watches(watches: &[Watch], slot: u32) {
    let _g = PTY_LOCK.lock();
    for w in watches {
        cancel_watch_locked(w, slot);
    }
}

/// Blocking helper used by `read`/`write`: register under the PTY lock, then
/// schedule with interrupts disabled and cancel on return.  This mirrors
/// `linux::pipe_block` and closes the "registered but not yet asleep" window.
fn block(id: u16, master: bool, read: bool, len: usize, slot: u32, deadline: u64) -> u8 {
    unsafe {
        let flags = cpu::save_and_disable();
        let r = prepare_wait(id, master, read, len, slot, deadline);
        if r == WAIT_SLEEPING {
            sched::schedule();
            cancel_wait(id, master, read, slot);
        }
        cpu::restore_flags(flags);
        r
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
    out[..n].copy_from_slice(&p.ready[..n]);
    p.ready.drain(..n);
    Some(n)
}

pub unsafe fn read(
    id: u16,
    master: bool,
    out: &mut [u8],
    pml4: u64,
    va: u64,
    nonblock: bool,
) -> i64 {
    // POSIX: a zero-byte read returns 0 without blocking.  Master reads in
    // packet mode write a status byte, so an empty buffer must be rejected
    // here rather than indexing `out` later.
    if out.is_empty() {
        return 0;
    }
    let deadline = crate::pit::ticks() + 60_000;
    let slot = crate::sched::current_pid();
    let use_wq = waitq_enabled();
    loop {
        let mut n: Option<usize> = None;
        let mut gone = false;
        let mut hung = false;
        let mut wakes = WakeList::new();
        {
            let _g = PTY_LOCK.lock();
            if let Some(Some(p)) = PTYS.get_mut(id as usize) {
                if p.used {
                    if master {
                        if p.packets {
                            if !p.pkt_events.is_empty() {
                                // A status event is a read on its own; the
                                // emulator treats it as terminal state, not
                                // data.
                                out[0] = p.pkt_events.remove(0);
                                n = Some(1);
                            } else if !p.out.is_empty() {
                                // Packet mode prefixes every data read with
                                // TIOCPKT_DATA (0).  VTE, xterm and tmux rely
                                // on this to distinguish control events from
                                // output bytes.
                                let mut count = 1usize;
                                out[0] = TIOCPKT_DATA;
                                if out.len() > 1 {
                                    let room = out.len() - 1;
                                    let take = room.min(p.out.len());
                                    out[1..1 + take].copy_from_slice(&p.out[..take]);
                                    p.out.drain(..take);
                                    count += take;
                                }
                                n = Some(count);
                                p.write_slave.drain_into(&mut wakes);
                                if p.wwait != 0 {
                                    wakes.push(p.wwait);
                                    p.wwait = 0;
                                }
                            } else {
                                gone = p.slave_refs == 0;
                                hung = p.hung_up;
                            }
                        } else if p.out.is_empty() {
                            gone = p.slave_refs == 0;
                            hung = p.hung_up;
                        } else {
                            let count = out.len().min(p.out.len());
                            out[..count].copy_from_slice(&p.out[..count]);
                            p.out.drain(..count);
                            n = Some(count);
                            // Draining master output makes room for a slave
                            // writer that returned EAGAIN/QUEUE-full.
                            p.write_slave.drain_into(&mut wakes);
                            if p.wwait != 0 {
                                wakes.push(p.wwait);
                                p.wwait = 0;
                            }
                        }
                    } else {
                        n = take_ready(p, out);
                        gone = p.master_refs == 0;
                        hung = p.hung_up;
                    }
                    if n.is_none() && !gone && !hung && !use_wq {
                        if master {
                            p.rwait_master = slot;
                        } else {
                            p.rwait_slave = slot;
                        }
                    }
                } else {
                    gone = true;
                }
            } else {
                gone = true;
            }
        }
        wakes.wake_now();
        if let Some(count) = n {
            if count == 0 {
                return 0;
            }
            if linux::write_user(pml4, va, &out[..count]).is_err() {
                return EFAULT as i64;
            }
            return count as i64;
        }
        if hung {
            return EIO as i64;
        }
        if gone {
            return 0;
        }
        if nonblock {
            return EAGAIN as i64;
        }
        if linux::signal_pending() {
            return EINTR as i64;
        }
        if crate::pit::ticks() >= deadline {
            return EAGAIN as i64;
        }
        if use_wq {
            block(id, master, true, 0, slot, deadline);
        } else {
            linux::block_ticks(2);
        }
    }
}

pub unsafe fn write(id: u16, master: bool, data: &[u8], nonblock: bool) -> i64 {
    let deadline = crate::pit::ticks() + 60_000;
    let slot = crate::sched::current_pid();
    loop {
        let mut full = false;
        let mut done = 0usize;
        let mut actions = Actions::new();
        let mut wakes = WakeList::new();
        {
            let _g = PTY_LOCK.lock();
            if let Some(Some(p)) = PTYS.get_mut(id as usize) {
                if !p.used || p.hung_up {
                    return EIO as i64;
                }
                if master {
                    done = input_bytes(p, data, &mut actions);
                } else {
                    if p.master_refs == 0 {
                        return EIO as i64;
                    }
                    if p.out.len() + data.len() > QUEUE {
                        full = true;
                    } else {
                        push_out_slice(p, data);
                        done = data.len();
                    }
                }
                if done > 0 {
                    // Both master input (line/echo) and slave output make
                    // something readable on the opposite side.  Waking both
                    // read queues is harmless: each task re-tests.
                    p.read_master.drain_into(&mut wakes);
                    p.read_slave.drain_into(&mut wakes);
                    if p.rwait_master != 0 {
                        wakes.push(p.rwait_master);
                        p.rwait_master = 0;
                    }
                    if p.rwait_slave != 0 {
                        wakes.push(p.rwait_slave);
                        p.rwait_slave = 0;
                    }
                }
            } else {
                return EIO as i64;
            }
        }
        wakes.wake_now();
        if done > 0 {
            actions.send();
            return done as i64;
        }
        if !full {
            return EIO as i64;
        }
        if nonblock {
            return EAGAIN as i64;
        }
        if linux::signal_pending() {
            return EINTR as i64;
        }
        if crate::pit::ticks() >= deadline {
            return EAGAIN as i64;
        }
        if waitq_enabled() {
            block(id, master, false, data.len(), slot, deadline);
        } else {
            linux::block_ticks(2);
        }
    }
}

pub unsafe fn readable_count(id: u16, master: bool) -> usize {
    let _g = PTY_LOCK.lock();
    match PTYS.get(id as usize) {
        Some(Some(p)) if p.used => {
            if master {
                if p.packets {
                    // Every pending read is at least one status byte.
                    p.pkt_events.len() + if p.out.is_empty() { 0 } else { p.out.len() + 1 }
                } else {
                    p.out.len()
                }
            } else {
                p.ready.len()
            }
        }
        _ => 0,
    }
}

/// ioctl on a PTY.  `pml4` is the caller's address space for user copies.
/// `caller` carries session/process-group identity for job-control ioctls.
pub unsafe fn ioctl(
    id: u16,
    master: bool,
    cmd: u32,
    arg: u64,
    pml4: u64,
    caller: Caller,
) -> Result<i64, i32> {
    let mut actions = Actions::new();
    let result = {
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
                let flush_in = matches!(arg as i32, 0 | 2);
                let flush_out = matches!(arg as i32, 1 | 2);
                match arg as i32 {
                    0 => {
                        p.line.clear();
                        p.ready.clear();
                    }
                    1 => p.out.clear(),
                    2 => {
                        p.line.clear();
                        p.ready.clear();
                        p.out.clear();
                    }
                    _ => return Err(EINVAL),
                }
                // In packet mode the master sees flushes as status events so
                // the terminal emulator can update its display state.
                if p.packets {
                    let mut ev = 0u8;
                    if flush_in {
                        ev |= TIOCPKT_FLUSHREAD;
                    }
                    if flush_out {
                        ev |= TIOCPKT_FLUSHWRITE;
                    }
                    if ev != 0 && p.pkt_events.len() < QUEUE {
                        p.pkt_events.push(ev);
                    }
                }
                Ok(0)
            }
            TIOCPKT => {
                if !master {
                    return Err(ENOTTY);
                }
                if arg == 0 {
                    return Err(EFAULT);
                }
                let mut b = [0u8; 4];
                linux::copy_from_user(pml4, arg, &mut b).map_err(|_| EFAULT)?;
                let on = i32::from_le_bytes(b) != 0;
                if p.packets != on {
                    p.packets = on;
                    p.pkt_events.clear();
                    if on {
                        // A newly enabled packet stream starts with a
                        // TIOCPKT_IOCTL event so the emulator re-reads the
                        // terminal state, as Linux's pty layer does.
                        p.pkt_events.push(TIOCPKT_IOCTL);
                    }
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
                if w != p.winsize {
                    p.winsize = w;
                    actions.push(signal_target(p), linux::SIGWINCH as u8);
                }
                Ok(0)
            }
            TIOCGPGRP => {
                if arg == 0 {
                    return Err(EFAULT);
                }
                linux::write_user(pml4, arg, &p.fg_pgrp.to_le_bytes()).map_err(|_| EFAULT)?;
                Ok(0)
            }
            TIOCSPGRP => {
                if arg == 0 {
                    return Err(EFAULT);
                }
                let mut b = [0u8; 4];
                linux::copy_from_user(pml4, arg, &mut b).map_err(|_| EFAULT)?;
                let pgrp = u32::from_le_bytes(b);
                if pgrp != 0 {
                    // The group leader of `pgrp` must exist and name itself as
                    // its process group, and (once a session owns the tty) it
                    // must belong to that session.
                    let valid = sched::task_mut(pgrp).is_some() && sched::get_pgid(pgrp) == pgrp;
                    if !valid {
                        return Err(EPERM);
                    }
                    if p.sid != 0 && sched::get_session(pgrp) != p.sid {
                        return Err(EPERM);
                    }
                }
                p.fg_pgrp = pgrp;
                Ok(0)
            }
            TIOCSCTTY => {
                if !caller.leader || caller.sid == 0 {
                    return Err(EPERM);
                }
                if p.sid != 0 && p.sid != caller.sid {
                    return Err(EPERM);
                }
                if p.hung_up {
                    return Err(ENOTTY);
                }
                p.sid = caller.sid;
                p.fg_pgrp = caller.pgrp;
                // A session owns at most one controlling terminal.
                for i in 0..MAX_PTYS {
                    if i != id as usize {
                        if let Some(Some(q)) = PTYS.get_mut(i) {
                            if q.used && q.sid == caller.sid {
                                q.sid = 0;
                                q.fg_pgrp = 0;
                            }
                        }
                    }
                }
                Ok(0)
            }
            TIOCNOTTY => {
                if caller.sid == 0 || p.sid != caller.sid {
                    return Err(ENOTTY);
                }
                // POSIX: a session leader's release sends SIGHUP/SIGCONT to
                // the former foreground group.  Other members detach the
                // session's terminal silently.
                let old_fg = p.fg_pgrp;
                p.sid = 0;
                p.fg_pgrp = 0;
                if caller.leader {
                    let target = if old_fg != 0 { old_fg } else { caller.sid };
                    actions.push(target, linux::SIGHUP as u8);
                    actions.push(target, linux::SIGCONT as u8);
                }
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
    };
    actions.send();
    result
}
