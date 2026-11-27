//! Native (`abi = 0`) signal delivery, job-control stops and terminal gates.
//!
//! Native signals share the per-task `linux::SigState` storage (actions,
//! pending mask and siginfo queue; the blocked mask lives in the task record) but never share the Linux delivery path: a
//! native trap frame is a `syscall::NativeRegs` saved by the `syscall` /
//! `int 0x80` entries, and the user-visible frame format is documented in
//! `docs/SHELL.md`.
//!
//! Delivery happens at native syscall return and at the timer interrupt (for
//! ring-3 code only).  A default stop signal stops the task through
//! `sched::job_stop_current`; SIGCONT resumes it in `queue`.  A fatal default
//! action marks `Task.exit_sig` and turns the task into a zombie, so
//! `SYS_WAIT_STATUS` can report `WIFSIGNALED`.
//!
//! `int 0x80` and `syscall` both build the same 18-register native frame, so
//! `SYS_SIGRETURN` restores the interrupted context on either entry.

use crate::idt::TrapFrame;
use crate::linux::{self, KSigAction, SigState};
use crate::sched;
use crate::syscall::NativeRegs;

pub const SIGHUP: u64 = 1;
pub const SIGINT: u64 = 2;
pub const SIGQUIT: u64 = 3;
pub const SIGILL: u64 = 4;
pub const SIGTRAP: u64 = 5;
pub const SIGABRT: u64 = 6;
pub const SIGBUS: u64 = 7;
pub const SIGFPE: u64 = 8;
pub const SIGKILL: u64 = 9;
pub const SIGUSR1: u64 = 10;
pub const SIGSEGV: u64 = 11;
pub const SIGPIPE: u64 = 13;
pub const SIGTERM: u64 = 15;
pub const SIGCHLD: u64 = 17;
pub const SIGCONT: u64 = 18;
pub const SIGSTOP: u64 = 19;
pub const SIGTSTP: u64 = 20;
pub const SIGTTIN: u64 = 21;
pub const SIGTTOU: u64 = 22;
pub const SIGWINCH: u64 = 28;

pub const SIG_MAX: u64 = 64;
pub const SIG_DFL: u64 = 0;
pub const SIG_IGN: u64 = 1;

/// User `struct ferrum_sigaction` (32 bytes).  `restorer` must point at the
/// native sigreturn trampoline; it is written as the handler's return address.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SigAction {
    pub handler: u64,
    pub flags: u64,
    pub restorer: u64,
    pub mask: u64,
}

impl SigAction {
    pub const fn new() -> Self {
        SigAction {
            handler: 0,
            flags: 0,
            restorer: 0,
            mask: 0,
        }
    }
}

/// Magic at the base of a native signal frame.  "FERRUMNS" little-endian.
const SIG_MAGIC: u64 = 0x4645_5252_554D_4E53;
/// magic + blocked (16) + 18 saved registers (144).
const SIG_FRAME_BYTES: u64 = 160;

const EINVAL: i64 = -1;
const ENOMEM: i64 = -2;
const ENOENT: i64 = -3;
const EFAULT: i64 = -5;
const EINTR: i64 = -7;

#[inline]
fn sig_bit(sig: u64) -> u64 {
    1u64 << (sig - 1)
}

pub fn is_job_stop(sig: u64) -> bool {
    matches!(sig, SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU)
}

fn job_stop_mask() -> u64 {
    sig_bit(SIGSTOP) | sig_bit(SIGTSTP) | sig_bit(SIGTTIN) | sig_bit(SIGTTOU)
}

/// Signals whose default action is to be ignored (POSIX).  SIGCONT also
/// resumes a stopped job before this check.
fn default_ignored(sig: u64) -> bool {
    matches!(sig, SIGCHLD | SIGCONT | SIGWINCH)
}

pub unsafe fn state_mut(pid: u32) -> Option<&'static mut SigState> {
    let t = sched::task_mut(pid)?;
    if (*t).sig_state == 0 {
        None
    } else {
        Some(&mut *((*t).sig_state as *mut SigState))
    }
}

unsafe fn ensure_state(pid: u32) -> Option<&'static mut SigState> {
    if let Some(s) = state_mut(pid) {
        return Some(s);
    }
    let p = linux::alloc_sig_state();
    if p == 0 {
        return None;
    }
    sched::set_sig_state(pid, p);
    Some(&mut *(p as *mut SigState))
}

pub fn pending() -> bool {
    linux::signal_pending()
}

/// POSIX exec signal reset for a native task: pending signals are discarded,
/// caught dispositions return to SIG_DFL, SIG_IGN stays ignored, and the
/// blocked mask is preserved.
pub unsafe fn reset_on_exec() {
    if let Some(st) = state_mut(sched::current_pid()) {
        st.pending = 0;
        for a in st.actions.iter_mut() {
            if a.handler != SIG_IGN {
                *a = KSigAction {
                    handler: SIG_DFL,
                    flags: 0,
                    restorer: 0,
                    mask: 0,
                };
            }
        }
    }
}

/// Queue one native signal.  Returns 0, `-ENOENT` for an unknown/foreign
/// target, or `-ENOMEM` when the signal state cannot be allocated.
pub fn queue(pid: u32, sig: u64) -> i64 {
    if sig == 0 {
        return match unsafe { sched::task_mut(pid) } {
            Some(_) => 0,
            None => ENOENT,
        };
    }
    if sig > SIG_MAX {
        return EINVAL;
    }
    unsafe {
        let Some(t) = sched::task_mut(pid) else {
            return ENOENT;
        };
        // Keep the two ABIs disjoint: a native kill never reaches a Linux
        // task and a kernel thread is not signalable.
        if (*t).used == 0 || (*t).user == 0 || (*t).abi != 0 || (*t).thread != 0 {
            return ENOENT;
        }
        if (*t).state == sched::TASK_ZOMBIE {
            return 0;
        }
        let me = sched::current();
        // SIGKILL cannot be caught, blocked or ignored.  A different task is
        // torn down directly; self-kill is queued so the syscall that sent it
        // can return first.
        if sig == SIGKILL && t != me {
            sched::kill_sig(pid, sig as u8);
            return 0;
        }
        let Some(st) = ensure_state(pid) else {
            return ENOMEM;
        };
        if sig == SIGCONT {
            // SIGCONT resumes even when blocked, and discards pending stops.
            st.pending &= !job_stop_mask();
            let handler = st.actions[SIGCONT as usize].handler;
            sched::job_continue_task(pid);
            if handler > SIG_IGN {
                st.pending |= sig_bit(SIGCONT);
            }
            sched::wake_sleeper(pid);
            return 0;
        }
        let handler = st.actions[sig as usize].handler;
        if handler == SIG_IGN {
            return 0;
        }
        if handler == SIG_DFL && default_ignored(sig) {
            return 0;
        }
        let blocked = (*t).sig_blocked & sig_bit(sig) != 0;
        // A default stop is queued and applied on the syscall-return /
        // preemption path.  That makes an interrupted read return EINTR and
        // lets SIGCONT resume it, instead of leaving the task asleep inside a
        // blocking syscall with the stop applied out-of-band.
        if is_job_stop(sig) && handler == SIG_DFL && !blocked {
            st.pending |= sig_bit(sig);
            sched::wake_sleeper(pid);
            return 0;
        }
        st.pending |= sig_bit(sig);
        sched::wake_sleeper(pid);
        0
    }
}

/// Send `sig` to every native process group leader whose pgid is `pgid`.
pub fn queue_pgrp(pgid: u32, sig: u64) -> usize {
    if pgid == 0 {
        return 0;
    }
    let mut n = 0usize;
    unsafe {
        for i in 0..sched::MAX_TASKS {
            let Some(t) = sched::task_mut(i as u32) else { continue };
            if (*t).used == 0
                || (*t).user == 0
                || (*t).abi != 0
                || (*t).thread != 0
                || (*t).pgid != pgid
            {
                continue;
            }
            if queue((*t).id, sig) >= 0 {
                n += 1;
            }
        }
    }
    n
}

/// Background terminal I/O gate for native tasks.  Mirrors
/// `linux::pty_background_gate`: SIGTTIN stops a background reader, SIGTTOU
/// stops a background writer only with TOSTOP.  A caught signal makes the
/// current call fail with EINTR; a blocked/ignored SIGTTIN fails the read with
/// EIO and a blocked/ignored SIGTTOU lets the write proceed.
pub fn background_gate(id: u16, is_write: bool) -> i64 {
    let pid = sched::current_pid();
    let my_pgrp = unsafe { sched::get_pgid(pid) };
    loop {
        let Some((_sid, fg)) = crate::pty::job_info(id) else {
            return 0;
        };
        if fg == 0 || my_pgrp == 0 || fg == my_pgrp {
            return 0;
        }
        if is_write && !crate::pty::tostop(id) {
            return 0;
        }
        let sig = if is_write { SIGTTOU } else { SIGTTIN };
        unsafe {
            if let Some(st) = state_mut(pid) {
                let blocked = sched::task_mut(pid)
                    .map(|t| (*t).sig_blocked & sig_bit(sig) != 0)
                    .unwrap_or(false);
                let handler = st.actions[sig as usize].handler;
                if blocked || handler == SIG_IGN {
                    return if is_write { 0 } else { -5 }; // EIO
                }
                if handler > SIG_IGN {
                    let _ = queue(pid, sig);
                    return EINTR;
                }
            }
            sched::job_stop_current(sig as u8);
        }
    }
}

fn write_sigframe(pml4: u64, sp: u64, blocked: u64, saved: &NativeRegs) -> bool {
    let mut buf = [0u8; SIG_FRAME_BYTES as usize];
    buf[0..8].copy_from_slice(&SIG_MAGIC.to_le_bytes());
    buf[8..16].copy_from_slice(&blocked.to_le_bytes());
    let vals: [u64; 18] = [
        saved.rax,
        saved.rdi,
        saved.rsi,
        saved.rdx,
        saved.r10,
        saved.r8,
        saved.r9,
        saved.user_rsp,
        saved.user_rip,
        saved.rflags,
        saved.rbx,
        saved.rbp,
        saved.r12,
        saved.r13,
        saved.r14,
        saved.r15,
        saved.rcx,
        saved.r11,
    ];
    for (i, v) in vals.iter().enumerate() {
        let off = 16 + i * 8;
        buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }
    unsafe { crate::user::copy_to_user(pml4, sp + 8, &buf).is_ok() }
}

/// Deliver at most one pending, unblocked signal to `frame`.  Returns true
/// when the handler was entered (the frame now points at user code).
pub unsafe fn deliver(frame: &mut NativeRegs) -> bool {
    let t = sched::current();
    if t.is_null() || (*t).abi != 0 || (*t).sig_state == 0 {
        return false;
    }
    let pml4 = (*t).pml4;
    let st = &mut *((*t).sig_state as *mut SigState);
    loop {
        let ready = st.pending & !(*t).sig_blocked;
        if ready == 0 {
            return false;
        }
        let sig = ready.trailing_zeros() as u64 + 1;
        st.pending &= !sig_bit(sig);
        let act = st.actions[sig as usize];
        if act.handler == SIG_IGN {
            continue;
        }
        if act.handler == SIG_DFL {
            if is_job_stop(sig) {
                sched::job_stop_current(sig as u8);
                continue;
            }
            if default_ignored(sig) {
                continue;
            }
            // Fatal default: record it for WIFSIGNALED and never come back.
            sched::kill_current_sig(sig as u8);
        }
        let saved = *frame;
        let Some(base) = saved.user_rsp.checked_sub(SIG_FRAME_BYTES + 16) else {
            sched::kill_current_sig(SIGSEGV as u8);
        };
        let sp = (base & !15) + 8;
        if sp < 0x1_0000 {
            sched::kill_current_sig(SIGSEGV as u8);
        }
        if !write_sigframe(pml4, sp, (*t).sig_blocked, &saved) {
            sched::kill_current_sig(SIGSEGV as u8);
        }
        if crate::user::copy_to_user(pml4, sp, &act.restorer.to_le_bytes()).is_err() {
            sched::kill_current_sig(SIGSEGV as u8);
        }
        (*t).sig_blocked |=
            (act.mask & !(sig_bit(SIGKILL) | sig_bit(SIGSTOP))) | sig_bit(sig);
        frame.user_rsp = sp;
        frame.user_rip = act.handler;
        frame.rdi = sig;
        frame.rsi = 0;
        frame.rdx = 0;
        frame.r8 = 0;
        frame.r9 = 0;
        frame.r10 = 0;
        frame.rax = 0;
        frame.rflags = (frame.rflags | 0x200) & !0x400;
        return true;
    }
}

/// Timer-interrupt delivery for native ring-3 code.  The full TrapFrame is
/// already saved, so any interrupted instruction is restartable.
pub fn deliver_trap(f: &mut TrapFrame) -> bool {
    if !f.is_user() {
        return false;
    }
    unsafe {
        let t = sched::current();
        if t.is_null() || (*t).abi != 0 || (*t).sig_state == 0 {
            return false;
        }
        let mut r = NativeRegs {
            rax: f.rax,
            rdi: f.rdi,
            rsi: f.rsi,
            rdx: f.rdx,
            r10: f.r10,
            r8: f.r8,
            r9: f.r9,
            user_rsp: f.rsp,
            user_rip: f.rip,
            rflags: f.rflags,
            rbx: f.rbx,
            rbp: f.rbp,
            r12: f.r12,
            r13: f.r13,
            r14: f.r14,
            r15: f.r15,
            rcx: f.rcx,
            r11: f.r11,
        };
        if !deliver(&mut r) {
            return false;
        }
        f.rax = r.rax;
        f.rdi = r.rdi;
        f.rsi = r.rsi;
        f.rdx = r.rdx;
        f.r10 = r.r10;
        f.r8 = r.r8;
        f.r9 = r.r9;
        f.rsp = r.user_rsp;
        f.rip = r.user_rip;
        f.rflags = r.rflags;
        f.rbx = r.rbx;
        f.rbp = r.rbp;
        f.r12 = r.r12;
        f.r13 = r.r13;
        f.r14 = r.r14;
        f.r15 = r.r15;
        f.rcx = r.rcx;
        f.r11 = r.r11;
    }
    true
}

pub unsafe fn sigaction(sig: u64, new_ptr: u64, old_ptr: u64, pml4: u64) -> i64 {
    if sig == 0 || sig > SIG_MAX || sig == SIGKILL || sig == SIGSTOP {
        return EINVAL;
    }
    let pid = sched::current_pid();
    let Some(st) = ensure_state(pid) else {
        return ENOMEM;
    };
    let idx = sig as usize;
    if new_ptr != 0 {
        let mut b = [0u8; 32];
        if crate::user::read_user(pml4, new_ptr, &mut b).is_err() {
            return EFAULT;
        }
        if old_ptr != 0 && crate::user::copy_to_user(pml4, old_ptr, &encode(&st.actions[idx])).is_err()
        {
            return EFAULT;
        }
        let handler = u64::from_le_bytes(b[0..8].try_into().unwrap());
        let restorer = u64::from_le_bytes(b[16..24].try_into().unwrap());
        if handler > SIG_IGN && restorer == 0 {
            // The handler's return address must be a valid trampoline.
            return EINVAL;
        }
        st.actions[idx] = KSigAction {
            handler,
            flags: u64::from_le_bytes(b[8..16].try_into().unwrap()),
            restorer,
            mask: u64::from_le_bytes(b[24..32].try_into().unwrap()),
        };
    } else if old_ptr != 0 {
        if crate::user::copy_to_user(pml4, old_ptr, &encode(&st.actions[idx])).is_err() {
            return EFAULT;
        }
    }
    0
}

fn encode(a: &KSigAction) -> [u8; 32] {
    let mut b = [0u8; 32];
    b[0..8].copy_from_slice(&a.handler.to_le_bytes());
    b[8..16].copy_from_slice(&a.flags.to_le_bytes());
    b[16..24].copy_from_slice(&a.restorer.to_le_bytes());
    b[24..32].copy_from_slice(&a.mask.to_le_bytes());
    b
}

pub unsafe fn sigprocmask(how: u64, set_ptr: u64, old_ptr: u64, pml4: u64) -> i64 {
    let pid = sched::current_pid();
    if set_ptr == 0 {
        if old_ptr != 0 {
            let old = sched::task_mut(pid).map(|t| (*t).sig_blocked).unwrap_or(0);
            if crate::user::copy_to_user(pml4, old_ptr, &old.to_le_bytes()).is_err() {
                return EFAULT;
            }
        }
        return 0;
    }
    let mut b = [0u8; 8];
    if crate::user::read_user(pml4, set_ptr, &mut b).is_err() {
        return EFAULT;
    }
    let set = u64::from_le_bytes(b) & !(sig_bit(SIGKILL) | sig_bit(SIGSTOP));
    let Some(_st) = ensure_state(pid) else {
        return ENOMEM;
    };
    let Some(t) = sched::task_mut(pid) else {
        return ENOENT;
    };
    let old = (*t).sig_blocked;
    (*t).sig_blocked = match how {
        0 => old | set,     // SIG_BLOCK
        1 => old & !set,    // SIG_UNBLOCK
        2 => set,           // SIG_SETMASK
        _ => return EINVAL,
    };
    if old_ptr != 0 && crate::user::copy_to_user(pml4, old_ptr, &old.to_le_bytes()).is_err() {
        return EFAULT;
    }
    0
}

/// Restore the interrupted context from the user signal frame at
/// `frame.user_rsp`.  Called for the native SYS_SIGRETURN trap.
pub unsafe fn sigreturn(frame: &mut NativeRegs) -> i64 {
    let pml4 = (*sched::current()).pml4;
    let mut b = [0u8; SIG_FRAME_BYTES as usize];
    if crate::user::read_user(pml4, frame.user_rsp, &mut b).is_err() {
        sched::kill_current_sig(SIGSEGV as u8);
    }
    let magic = u64::from_le_bytes(b[0..8].try_into().unwrap());
    if magic != SIG_MAGIC {
        sched::kill_current_sig(SIGSEGV as u8);
    }
    let blocked = u64::from_le_bytes(b[8..16].try_into().unwrap())
        & !(sig_bit(SIGKILL) | sig_bit(SIGSTOP));
    if let Some(t) = sched::task_mut(sched::current_pid()) {
        (*t).sig_blocked = blocked;
    }
    let mut v = [0u64; 18];
    for i in 0..18 {
        let off = 16 + i * 8;
        v[i] = u64::from_le_bytes(b[off..off + 8].try_into().unwrap());
    }
    frame.rax = v[0];
    frame.rdi = v[1];
    frame.rsi = v[2];
    frame.rdx = v[3];
    frame.r10 = v[4];
    frame.r8 = v[5];
    frame.r9 = v[6];
    frame.user_rsp = v[7];
    frame.user_rip = v[8];
    frame.rflags = (v[9] | 0x200) & !0x400;
    frame.rbx = v[10];
    frame.rbp = v[11];
    frame.r12 = v[12];
    frame.r13 = v[13];
    frame.r14 = v[14];
    frame.r15 = v[15];
    frame.rcx = v[16];
    frame.r11 = v[17];
    v[0] as i64
}
