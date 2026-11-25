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

// 256 slots fit the existing `u8` slot index (0..=255) exactly.  Only the
// numeric cap changes here: another stream owns this file for task-capacity
// reasons, so the index type is deliberately untouched beyond this bound.
pub const MAX_PIDFDS: usize = 256;

#[derive(Clone, Copy)]
struct PidFd {
    used: bool,
    pid: u32,
    tid: u32,
    group_gen: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CreateError {
    NoTask,
    TableFull,
}

static mut PIDFDS: [PidFd; MAX_PIDFDS] = [PidFd {
    used: false,
    pid: 0,
    tid: 0,
    group_gen: 0,
}; MAX_PIDFDS];

/// Capture a Linux thread-group leader by raw scheduler slot.  Returns the
/// pidfd table index, `NoTask` when the target is absent/native/not a leader,
/// or `TableFull` when the bounded table is exhausted.
pub fn create(pid: u32) -> Result<u8, CreateError> {
    unsafe {
        let Some(t) = sched::task_mut(pid) else {
            return Err(CreateError::NoTask);
        };
        if (*t).abi != ABI_LINUX
            || (*t).thread != 0
            || (*t).id != pid
            || (*t).tgid != pid
        {
            return Err(CreateError::NoTask);
        }
        let tid = (*t).tid;
        let group_gen = (*t).group_gen;
        for i in 0..MAX_PIDFDS {
            if !PIDFDS[i].used {
                PIDFDS[i] = PidFd {
                    used: true,
                    pid,
                    tid,
                    group_gen,
                };
                return Ok(i as u8);
            }
        }
    }
    Err(CreateError::TableFull)
}

/// Resolve the task captured by a pidfd.  A changed group generation, a
/// different slot identity, a reaped slot or a non-Linux replacement all
/// resolve to `None`; zombies still resolve so signal delivery can report the
/// same success as `kill(2)` on a zombie.
pub fn task(id: u8) -> Option<*mut sched::Task> {
    unsafe {
        let i = id as usize;
        if i >= MAX_PIDFDS || !PIDFDS[i].used {
            return None;
        }
        let p = PIDFDS[i];
        let t = sched::task_mut(p.pid)?;
        if (*t).abi != ABI_LINUX
            || (*t).thread != 0
            || (*t).id != p.pid
            || (*t).tgid != p.pid
            || (*t).group_gen != p.group_gen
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
    unsafe {
        let i = id as usize;
        if i < MAX_PIDFDS {
            PIDFDS[i].used = false;
        }
    }
}

/// True once the captured task is a zombie or its pid slot was reaped/reused.
pub fn exited(id: u8) -> bool {
    match task(id) {
        Some(t) => unsafe { (*t).state == sched::TASK_ZOMBIE },
        None => true,
    }
}
