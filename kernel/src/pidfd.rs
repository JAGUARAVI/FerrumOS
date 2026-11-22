//! Linux `pidfd_open` process handles.
//!
//! A pidfd is a stable descriptor for one process instance.  The table stores
//! `(pid, tid)`: `tid` is unique for the lifetime of a Linux task, so a pid
//! reused after reaping does not silently retarget an old pidfd.  Readiness is
//! "the task is zombie or its slot was reaped"; `pidfd_send_signal` reuses the
//! existing `queue_signal` delivery path.  This is deliberately smaller than
//! Linux: no `pidfd_getfd`, `CLONE_PIDFD`, ioctl introspection or siginfo.

use crate::sched;

pub const MAX_PIDFDS: usize = 32;

#[derive(Clone, Copy)]
struct PidFd {
    used: bool,
    pid: u32,
    tid: u32,
}

static mut PIDFDS: [PidFd; MAX_PIDFDS] = [PidFd {
    used: false,
    pid: 0,
    tid: 0,
}; MAX_PIDFDS];

/// Capture a task by pid.  Returns the pidfd table index, or `None` when the
/// task does not exist or the table is full.
pub fn create(pid: u32) -> Option<u8> {
    unsafe {
        let t = sched::task_mut(pid)?;
        if (*t).used == 0 {
            return None;
        }
        let tid = (*t).tid;
        for i in 0..MAX_PIDFDS {
            if !PIDFDS[i].used {
                PIDFDS[i] = PidFd {
                    used: true,
                    pid,
                    tid,
                };
                return Some(i as u8);
            }
        }
        None
    }
}

pub fn pid(id: u8) -> Option<u32> {
    unsafe {
        let i = id as usize;
        if i < MAX_PIDFDS && PIDFDS[i].used {
            Some(PIDFDS[i].pid)
        } else {
            None
        }
    }
}

pub fn release(id: u8) {
    unsafe {
        let i = id as usize;
        if i < MAX_PIDFDS {
            PIDFDS[i].used = false;
        }
    }
}

/// True once the captured task has exited or its pid slot was reused.
pub fn exited(id: u8) -> bool {
    unsafe {
        let i = id as usize;
        if i >= MAX_PIDFDS || !PIDFDS[i].used {
            return true;
        }
        let p = PIDFDS[i];
        match sched::task_mut(p.pid) {
            Some(t) if (*t).used != 0
                && (p.tid == 0 || (*t).tid == 0 || (*t).tid == p.tid) =>
            {
                (*t).state == sched::TASK_ZOMBIE
            }
            _ => true,
        }
    }
}
