//! Bounded inotify core.
//!
//! Instances, watches and per-instance event rings are fixed-size statics, so
//! a user cannot grow kernel memory without bound.  VFS operations call
//! [`notify`]/[`delete_node`] to enqueue events for watches on the affected
//! node (or on its parent directory).
//!
//! All three tables and the cookie counter live inside [`STATE`], the lock
//! that serialises them, so every mutation below is a plain field write through
//! the guard instead of a `static mut` dereference.  `ACTIVE` stays outside as
//! an atomic: it is read on the VFS notify path *before* taking the lock, which
//! is what makes the no-watch case free.

use crate::sync::IrqLock;
use core::sync::atomic::{AtomicU32, Ordering};

pub const IN_ACCESS: u32 = 0x0000_0001;
pub const IN_MODIFY: u32 = 0x0000_0002;
pub const IN_ATTRIB: u32 = 0x0000_0004;
pub const IN_CLOSE_WRITE: u32 = 0x0000_0008;
pub const IN_CLOSE_NOWRITE: u32 = 0x0000_0010;
pub const IN_OPEN: u32 = 0x0000_0020;
pub const IN_MOVED_FROM: u32 = 0x0000_0040;
pub const IN_MOVED_TO: u32 = 0x0000_0080;
pub const IN_CREATE: u32 = 0x0000_0100;
pub const IN_DELETE: u32 = 0x0000_0200;
pub const IN_DELETE_SELF: u32 = 0x0000_0400;
pub const IN_MOVE_SELF: u32 = 0x0000_0800;
pub const IN_UNMOUNT: u32 = 0x0000_2000;
pub const IN_Q_OVERFLOW: u32 = 0x0000_4000;
pub const IN_IGNORED: u32 = 0x0000_8000;
pub const IN_ONLYDIR: u32 = 0x0100_0000;
pub const IN_DONT_FOLLOW: u32 = 0x0200_0000;
pub const IN_EXCL_UNLINK: u32 = 0x0400_0000;
pub const IN_MASK_CREATE: u32 = 0x1000_0000;
pub const IN_MASK_ADD: u32 = 0x2000_0000;
pub const IN_ISDIR: u32 = 0x4000_0000;
pub const IN_ONESHOT: u32 = 0x8000_0000;
pub const IN_ALL_EVENTS: u32 = 0x0000_0fff;

pub const ENOMEM: i64 = -12;
pub const EINVAL: i64 = -22;
pub const ENOENT: i64 = -2;
pub const ENOSPC: i64 = -28;
pub const EEXIST: i64 = -17;
pub const EAGAIN: i64 = -11;

const MAX_INSTANCES: usize = 64;
const MAX_WATCHES: usize = 64;
const EVENT_RING: usize = 32;
/// Capacity including the NUL, matching `vfs::NAME_MAX` and FFS2's 255-byte
/// on-disk limit.  An event carries the full child name; nothing is truncated.
///
/// Cost: an `Event` is 276 bytes, so the whole table is
/// `MAX_INSTANCES * EVENT_RING * 276` = 565,248 bytes (552 KiB) of `.data`.
/// Before the name widen it was 84 bytes per event (172,032 bytes total), so
/// the widen adds 393,216 bytes (384 KiB).  It is a fixed table rather than
/// heap because the Linux ABI's inotify ring must stay allocation-free on the
/// notify path; the earlier 64-byte name held only 63 usable bytes and would
/// have emitted a truncated child name for a legal 255-byte FFS2 entry.
const NAME_MAX: usize = crate::vfs::NAME_MAX;

#[derive(Clone, Copy)]
struct Watch {
    used: bool,
    /// `instance` follows the object-id widening (`u16`); `node` is a VFS
    /// node index, `u32` since the node table grows past 65536 entries.
    instance: u16,
    node: u32,
    wd: i32,
    mask: u32,
}

const EMPTY_WATCH: Watch = Watch {
    used: false,
    instance: 0,
    node: 0,
    wd: 0,
    mask: 0,
};

#[derive(Clone, Copy)]
struct Event {
    used: bool,
    wd: i32,
    mask: u32,
    cookie: u32,
    /// Byte length of `name` (0 for events on the watched object itself);
    /// `u16` because a 255-byte name does not fit in a byte.
    name_len: u16,
    name: [u8; NAME_MAX],
}

const EMPTY_EVENT: Event = Event {
    used: false,
    wd: 0,
    mask: 0,
    cookie: 0,
    name_len: 0,
    name: [0; NAME_MAX],
};

struct Instance {
    used: bool,
    next_wd: i32,
    head: usize,
    count: usize,
    overflow: bool,
    events: [Event; EVENT_RING],
}

const EMPTY_INSTANCE: Instance = Instance {
    used: false,
    // Zero keeps the whole 552 KiB table in .bss instead of .data.  The
    // first watch sets this to 1 (see `add_watch`).
    next_wd: 0,
    head: 0,
    count: 0,
    overflow: false,
    events: [EMPTY_EVENT; EVENT_RING],
};

static ACTIVE: AtomicU32 = AtomicU32::new(0);

/// The bytes protected by [`STATE`]: instances, watches and the cookie
/// counter were all guarded by the same lock before this conversion.
struct InotifyState {
    instances: [Instance; MAX_INSTANCES],
    watches: [Watch; MAX_WATCHES],
    cookie: u32,
}

static STATE: IrqLock<InotifyState> = IrqLock::new(InotifyState {
    instances: [EMPTY_INSTANCE; MAX_INSTANCES],
    watches: [EMPTY_WATCH; MAX_WATCHES],
    // Zero, not one: a non-zero field would move the whole 552 KiB table
    // from `.bss` into the loaded image.  `next_cookie` maps 0 to 1, exactly
    // like `next_wd` above.
    cookie: 0,
});

/// Kernel limits surfaced through `/proc/sys/fs/inotify/*`.  They are the
/// fixed table sizes `init`/`add_watch` enforce.
pub fn max_instances() -> usize {
    MAX_INSTANCES
}

pub fn max_watches() -> usize {
    MAX_WATCHES
}

pub fn event_ring() -> usize {
    EVENT_RING
}

pub fn init() -> Option<u16> {
    let mut st = STATE.lock();
    for (i, inst) in st.instances.iter_mut().enumerate() {
        if !inst.used {
            *inst = EMPTY_INSTANCE;
            inst.used = true;
            return Some(i as u16);
        }
    }
    None
}

pub fn release(id: u16) {
    let mut st = STATE.lock();
    let i = id as usize;
    if i >= MAX_INSTANCES || !st.instances[i].used {
        return;
    }
    for w in st.watches.iter_mut() {
        if w.used && w.instance == id {
            *w = EMPTY_WATCH;
            ACTIVE.fetch_sub(1, Ordering::Relaxed);
        }
    }
    st.instances[i] = EMPTY_INSTANCE;
}

fn valid_event_mask(mask: u32) -> bool {
    mask & !(IN_ALL_EVENTS
        | IN_ONLYDIR
        | IN_DONT_FOLLOW
        | IN_EXCL_UNLINK
        | IN_MASK_CREATE
        | IN_MASK_ADD
        | IN_ONESHOT) == 0
}

pub fn add_watch(id: u16, node: u32, mask: u32) -> i64 {
    if !valid_event_mask(mask) || mask & IN_ALL_EVENTS == 0 {
        return EINVAL;
    }
    let mut st = STATE.lock();
    let ii = id as usize;
    if ii >= MAX_INSTANCES || !st.instances[ii].used {
        return EINVAL;
    }
    // At most one watch per (instance, node); find its index instead of
    // holding an iterator borrow across the mutation below.
    let existing = st
        .watches
        .iter()
        .position(|w| w.used && w.instance == id && w.node == node);
    if let Some(w) = existing {
        if mask & IN_MASK_CREATE != 0 {
            return EEXIST;
        }
        let wd = st.watches[w].wd;
        if mask & IN_MASK_ADD != 0 {
            st.watches[w].mask |= mask & (IN_ALL_EVENTS | IN_ONESHOT);
        } else {
            st.watches[w].mask = mask & (IN_ALL_EVENTS | IN_ONESHOT);
        }
        return wd as i64;
    }
    let mut wd = st.instances[ii].next_wd;
    if wd == 0 {
        wd = 1;
    }
    st.instances[ii].next_wd = wd.wrapping_add(1);
    for w in st.watches.iter_mut() {
        if !w.used {
            *w = Watch {
                used: true,
                instance: id,
                node,
                wd,
                mask: mask & (IN_ALL_EVENTS | IN_ONESHOT),
            };
            ACTIVE.fetch_add(1, Ordering::Relaxed);
            return wd as i64;
        }
    }
    ENOSPC
}

fn push(inst: &mut Instance, ev: Event) {
    if inst.count >= EVENT_RING {
        inst.overflow = true;
        return;
    }
    let pos = (inst.head + inst.count) % EVENT_RING;
    inst.events[pos] = ev;
    inst.count += 1;
}

pub fn rm_watch(id: u16, wd: i32) -> i64 {
    let mut st = STATE.lock();
    let ii = id as usize;
    if ii >= MAX_INSTANCES || !st.instances[ii].used {
        return EINVAL;
    }
    for i in 0..MAX_WATCHES {
        if st.watches[i].used && st.watches[i].instance == id && st.watches[i].wd == wd {
            st.watches[i] = EMPTY_WATCH;
            ACTIVE.fetch_sub(1, Ordering::Relaxed);
            push(
                &mut st.instances[ii],
                Event {
                    used: true,
                    wd,
                    mask: IN_IGNORED,
                    cookie: 0,
                    name_len: 0,
                    name: [0; NAME_MAX],
                },
            );
            return 0;
        }
    }
    EINVAL
}

pub fn next_cookie() -> u32 {
    let mut st = STATE.lock();
    let c = if st.cookie == 0 { 1 } else { st.cookie };
    st.cookie = c.wrapping_add(1).max(1);
    c
}

/// Enqueue `mask` for watches on `node`.  `name` is the directory-entry name
/// for child events (empty for events on the watched object itself).
pub fn notify(node: u32, mask: u32, cookie: u32, name: &[u8]) {
    if mask & IN_ALL_EVENTS == 0 || ACTIVE.load(Ordering::Relaxed) == 0 {
        return;
    }
    let mut st = STATE.lock();
    for i in 0..MAX_WATCHES {
        if !st.watches[i].used || st.watches[i].node != node {
            continue;
        }
        let watch = st.watches[i];
        let event_bits = mask & IN_ALL_EVENTS;
        if watch.mask & event_bits == 0 {
            continue;
        }
        let ii = watch.instance as usize;
        if ii >= MAX_INSTANCES || !st.instances[ii].used {
            continue;
        }
        if name.len() >= NAME_MAX {
            // VFS rejects longer names before they can reach a watch, so
            // this is a kernel bug; drop the event rather than silently
            // emitting a truncated name.
            debug_assert!(false, "inotify: name exceeds NAME_MAX");
            continue;
        }
        let nlen = name.len();
        let mut ev = Event {
            used: true,
            wd: watch.wd,
            mask: event_bits & watch.mask,
            cookie,
            name_len: nlen as u16,
            name: [0; NAME_MAX],
        };
        ev.name[..nlen].copy_from_slice(&name[..nlen]);
        push(&mut st.instances[ii], ev);
        if watch.mask & IN_ONESHOT != 0 {
            st.watches[i] = EMPTY_WATCH;
            ACTIVE.fetch_sub(1, Ordering::Relaxed);
            push(
                &mut st.instances[ii],
                Event {
                    used: true,
                    wd: watch.wd,
                    mask: IN_IGNORED,
                    cookie: 0,
                    name_len: 0,
                    name: [0; NAME_MAX],
                },
            );
        }
    }
}

/// A watched object is going away: report DELETE_SELF/IGNORED and drop its
/// watches.
pub fn delete_node(node: u32) {
    if ACTIVE.load(Ordering::Relaxed) == 0 {
        return;
    }
    let mut st = STATE.lock();
    for i in 0..MAX_WATCHES {
        if !st.watches[i].used || st.watches[i].node != node {
            continue;
        }
        let watch = st.watches[i];
        st.watches[i] = EMPTY_WATCH;
        ACTIVE.fetch_sub(1, Ordering::Relaxed);
        let ii = watch.instance as usize;
        if ii < MAX_INSTANCES && st.instances[ii].used {
            push(
                &mut st.instances[ii],
                Event {
                    used: true,
                    wd: watch.wd,
                    mask: IN_DELETE_SELF | IN_IGNORED,
                    cookie: 0,
                    name_len: 0,
                    name: [0; NAME_MAX],
                },
            );
        }
    }
}

pub fn pending(id: u16) -> bool {
    let st = STATE.lock();
    let i = id as usize;
    i < MAX_INSTANCES && st.instances[i].used
        && (st.instances[i].count > 0 || st.instances[i].overflow)
}

/// Pop one event into the Linux `struct inotify_event` wire format.  Returns
/// bytes written (16 + aligned name), 0 if empty, or EINVAL if the buffer is
/// too small for the next event.
pub fn read(id: u16, out: &mut [u8]) -> i64 {
    let mut st = STATE.lock();
    let i = id as usize;
    if i >= MAX_INSTANCES || !st.instances[i].used {
        return EINVAL;
    }
    if st.instances[i].count == 0 {
        if st.instances[i].overflow {
            st.instances[i].overflow = false;
            if out.len() < 16 {
                return EINVAL;
            }
            for b in out[..16].iter_mut() {
                *b = 0;
            }
            out[0..4].copy_from_slice(&(-1i32).to_le_bytes());
            out[4..8].copy_from_slice(&IN_Q_OVERFLOW.to_le_bytes());
            return 16;
        }
        return 0;
    }
    let ev = st.instances[i].events[st.instances[i].head];
    let name_len = ev.name_len as usize;
    let payload = if name_len == 0 {
        0
    } else {
        (name_len + 1 + 15) & !15
    };
    let total = 16 + payload;
    if out.len() < total {
        return EINVAL;
    }
    for b in out[..total].iter_mut() {
        *b = 0;
    }
    out[0..4].copy_from_slice(&ev.wd.to_le_bytes());
    out[4..8].copy_from_slice(&ev.mask.to_le_bytes());
    out[8..12].copy_from_slice(&ev.cookie.to_le_bytes());
    out[12..16].copy_from_slice(&(payload as u32).to_le_bytes());
    if name_len != 0 {
        out[16..16 + name_len].copy_from_slice(&ev.name[..name_len]);
    }
    st.instances[i].head = (st.instances[i].head + 1) % EVENT_RING;
    st.instances[i].count -= 1;
    total as i64
}
