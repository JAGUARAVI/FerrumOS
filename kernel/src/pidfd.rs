//! Linux `pidfd_open` process handles.
//!
//! A pidfd is a stable descriptor for one process instance.  The table stores
//! `(pid, tid, group_gen)`: `group_gen` is the scheduler's thread-group
//! generation and is the identity that survives a slot reset, so a pid reused
//! after reaping never silently retargets an old pidfd.  Readiness is "the
//! task is a zombie or its slot was reaped/reused"; `pidfd_send_signal`
//! resolves the same identity, then reuses the normal signal-permission and
//! delivery path.  `clone3(CLONE_PIDFD)` uses the same table: the fork path
//! captures the child's raw slot and generation before the child can run, then
//! installs a CLOEXEC descriptor in the parent.  This is deliberately smaller
//! than Linux: only thread-group leaders are captured, and there is no
//! ioctl introspection or siginfo payload.

use crate::linux::ABI_LINUX;
use crate::sched;
use crate::sync::IrqLock;

// 256 slots fit the existing `u8` slot index (0..=255) exactly.  Only the
// numeric cap changes here: another stream owns this file for task-capacity
// reasons, so the index type is deliberately untouched beyond this bound.
pub const MAX_PIDFDS: usize = 256;

#[derive(Clone, Copy)]
struct PidFd {
    used: bool,
    /// Slot number plus thread-group generation: resolves to this exact task,
    /// never to a later occupant of the same slot.
    handle: sched::TaskHandle,
    /// Thread id captured at open time (0 = not yet known).
    tid: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CreateError {
    NoTask,
    TableFull,
}

/// A zero generation never matches a live slot, so an unused entry cannot be
/// resolved even if its slot number is valid.
static EMPTY_HANDLE: sched::TaskHandle = sched::TaskHandle::unused();

const EMPTY_PIDFD: PidFd = PidFd {
    used: false,
    handle: EMPTY_HANDLE,
    tid: 0,
};

/// The handle table is owned by the lock that serialises it.  Before this
/// conversion `create`/`release` wrote the array with no lock at all.
static PIDFDS: IrqLock<[PidFd; MAX_PIDFDS]> = IrqLock::new([EMPTY_PIDFD; MAX_PIDFDS]);

/// Capture a Linux thread-group leader by raw scheduler slot.  Returns the
/// pidfd table index, `NoTask` when the target is absent/native/not a leader,
/// or `TableFull` when the bounded table is exhausted.
pub fn create(pid: u32) -> Result<u8, CreateError> {
    // Resolve and validate the target before taking the table lock: the
    // scheduler is never called with a pidfd-table guard held.
    let (handle, tid) = unsafe {
        let Some(h) = sched::task_handle(pid) else {
            return Err(CreateError::NoTask);
        };
        let Some(t) = sched::resolve(h) else {
            return Err(CreateError::NoTask);
        };
        if (*t).abi != ABI_LINUX || (*t).thread != 0 || (*t).id != pid || (*t).tgid != pid {
            return Err(CreateError::NoTask);
        }
        (h, (*t).tid)
    };
    let mut table = PIDFDS.lock();
    for (i, slot) in table.iter_mut().enumerate() {
        if !slot.used {
            *slot = PidFd {
                used: true,
                handle,
                tid,
            };
            return Ok(i as u8);
        }
    }
    Err(CreateError::TableFull)
}

/// Resolve the task captured by a pidfd.  A changed group generation, a
/// different slot identity, a reaped slot or a non-Linux replacement all
/// resolve to `None`; zombies still resolve so signal delivery can report the
/// same success as `kill(2)` on a zombie.
pub fn task(id: u8) -> Option<*mut sched::Task> {
    // Copy the captured identity out, drop the lock, then resolve the task:
    // no scheduler or signal path ever runs under the pidfd-table lock.
    let p = {
        let table = PIDFDS.lock();
        let p = *table.get(id as usize)?;
        if !p.used {
            return None;
        }
        p
    };
    unsafe {
        // `resolve` rejects a reaped or reused slot; the remaining checks pin
        // the PID identity and the leader/thread shape.
        let t = sched::resolve(p.handle)?;
        let pid = p.handle.slot();
        if (*t).abi != ABI_LINUX
            || (*t).thread != 0
            || (*t).id != pid
            || (*t).tgid != pid
            || (p.tid != 0 && (*t).tid != p.tid)
        {
            return None;
        }
        Some(t)
    }
}

pub fn pid(id: u8) -> Option<u32> {
    task(id).map(|t| unsafe { (*t).id })
}

pub fn release(id: u8) {
    let mut table = PIDFDS.lock();
    if let Some(slot) = table.get_mut(id as usize) {
        slot.used = false;
    }
}

/// True once the captured task is a zombie or its pid slot was reaped/reused.
pub fn exited(id: u8) -> bool {
    match task(id) {
        Some(t) => unsafe { (*t).state == sched::TASK_ZOMBIE },
        None => true,
    }
}
