//! Signals, `rt_sigaction`, and the x86_64 signal-frame contract.
//!
//! Signals are the largest piece of the Linux ABI that is *not* a simple
//! syscall translation.  Delivering a signal means:
//!
//! 1. choosing a handler from the process's `sighand` table;
//! 2. building an `rt_sigframe` on the user stack containing `siginfo_t`,
//!    `ucontext_t` (with saved general registers, FPU state and signal mask);
//! 3. setting up the handler call with `SA_SIGINFO`/`SA_RESTORER` semantics;
//! 4. entering the handler; and
//! 5. on `rt_sigreturn`, restoring the frame and the mask.
//!
//! FerrumOS currently has no signal mechanism at all.  This module fixes the
//! wire formats and validation rules so the integration cannot silently pick
//! the wrong `sigaction` size (glibc's `struct sigaction` is 152 bytes, while
//! the kernel `rt_sigaction` ABI is the 32-byte `kernel_sigaction`).

#![allow(non_upper_case_globals)]

use crate::linux_abi::errno::Errno;

pub const SIGHUP: u32 = 1;
pub const SIGINT: u32 = 2;
pub const SIGQUIT: u32 = 3;
pub const SIGILL: u32 = 4;
pub const SIGTRAP: u32 = 5;
pub const SIGABRT: u32 = 6;
pub const SIGBUS: u32 = 7;
pub const SIGFPE: u32 = 8;
pub const SIGKILL: u32 = 9;
pub const SIGUSR1: u32 = 10;
pub const SIGSEGV: u32 = 11;
pub const SIGUSR2: u32 = 12;
pub const SIGPIPE: u32 = 13;
pub const SIGALRM: u32 = 14;
pub const SIGTERM: u32 = 15;
pub const SIGSTKFLT: u32 = 16;
pub const SIGCHLD: u32 = 17;
pub const SIGCONT: u32 = 18;
pub const SIGSTOP: u32 = 19;
pub const SIGTSTP: u32 = 20;
pub const SIGTTIN: u32 = 21;
pub const SIGTTOU: u32 = 22;
pub const SIGURG: u32 = 23;
pub const SIGXCPU: u32 = 24;
pub const SIGXFSZ: u32 = 25;
pub const SIGVTALRM: u32 = 26;
pub const SIGPROF: u32 = 27;
pub const SIGWINCH: u32 = 28;
pub const SIGIO: u32 = 29;
pub const SIGPWR: u32 = 30;
pub const SIGSYS: u32 = 31;
/// Kernel-level real-time signals are 32..=64.  glibc reserves 32 and 33 for
/// NPTL internals, so userspace `SIGRTMIN` is 34 and `SIGRTMAX` is 64.
pub const SIGRTMIN_KERNEL: u32 = 32;
pub const SIGRTMIN_GLIBC: u32 = 34;
pub const SIGRTMAX: u32 = 64;
pub const NSIG: u32 = 65;

pub const SIG_DFL: u64 = 0;
pub const SIG_IGN: u64 = 1;

pub const SA_NOCLDSTOP: u64 = 0x0000_0001;
pub const SA_NOCLDWAIT: u64 = 0x0000_0002;
pub const SA_SIGINFO: u64 = 0x0000_0004;
pub const SA_ONSTACK: u64 = 0x0800_0000;
pub const SA_RESTART: u64 = 0x1000_0000;
pub const SA_NODEFER: u64 = 0x4000_0000;
pub const SA_RESETHAND: u64 = 0x8000_0000;
pub const SA_RESTORER: u64 = 0x0400_0000;
pub const SA_UNSUPPORTED: u64 = 0x0000_0400;
pub const SA_EXPOSE_TAGBITS: u64 = 0x0000_0800;

pub const SIG_BLOCK: u32 = 0;
pub const SIG_UNBLOCK: u32 = 1;
pub const SIG_SETMASK: u32 = 2;

pub const SS_ONSTACK: i32 = 1;
pub const SS_DISABLE: i32 = 2;
pub const SS_AUTODISARM: u32 = 0x8000_0000;

pub const MINSIGSTKSZ: u64 = 2048;
pub const SIGSTKSZ: u64 = 8192;

pub const SI_USER: i32 = 0;
pub const SI_KERNEL: i32 = 0x80;
pub const SI_QUEUE: i32 = -1;
pub const SI_TIMER: i32 = -2;
pub const SI_MESGQ: i32 = -3;
pub const SI_ASYNCIO: i32 = -4;
pub const SI_SIGIO: i32 = -5;
pub const SI_TKILL: i32 = -6;
pub const SI_ASYNCNL: i32 = -60;

pub const CLD_EXITED: i32 = 1;
pub const CLD_KILLED: i32 = 2;
pub const CLD_DUMPED: i32 = 3;
pub const CLD_TRAPPED: i32 = 4;
pub const CLD_STOPPED: i32 = 5;
pub const CLD_CONTINUED: i32 = 6;

/// The kernel's 32-byte `rt_sigaction` structure.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KernelSigAction {
    pub handler: u64,
    pub flags: u64,
    pub restorer: u64,
    pub mask: u64,
}
const _: () = assert!(core::mem::size_of::<KernelSigAction>() == 32);

/// glibc's userspace `struct sigaction` is 152 bytes on x86_64; it is *not*
/// what `rt_sigaction` copies.  Keeping the constant here prevents a shim from
/// using `size_of::<libc::sigaction>()` by mistake.
pub const GLIBC_SIGACTION_SIZE: usize = 152;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct StackT {
    pub ss_sp: u64,
    pub ss_flags: i32,
    pub __pad: u32,
    pub ss_size: u64,
}
const _: () = assert!(core::mem::size_of::<StackT>() == 24);

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SigSet {
    pub bits: u64,
}
const _: () = assert!(core::mem::size_of::<SigSet>() == 8);

impl SigSet {
    pub const fn empty() -> Self {
        SigSet { bits: 0 }
    }

    pub const fn contains(&self, sig: u32) -> bool {
        sig >= 1 && sig <= 64 && (self.bits & (1u64 << (sig - 1))) != 0
    }

    pub fn add(&mut self, sig: u32) {
        if sig >= 1 && sig <= 64 {
            self.bits |= 1u64 << (sig - 1);
        }
    }

    pub fn remove(&mut self, sig: u32) {
        if sig >= 1 && sig <= 64 {
            self.bits &= !(1u64 << (sig - 1));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalError {
    BadSignal,
    Uncatchable,
    BadHow,
    BadSetSize,
    BadStack,
    BadRestorer,
    NoFrame,
}

impl SignalError {
    pub const fn to_errno(self) -> Errno {
        match self {
            SignalError::BadSignal
            | SignalError::BadHow
            | SignalError::BadSetSize
            | SignalError::BadStack => Errno::EINVAL,
            SignalError::Uncatchable => Errno::EINVAL,
            SignalError::BadRestorer | SignalError::NoFrame => Errno::EFAULT,
        }
    }
}

/// Validate `rt_sigaction(sig, act, oldact, sigsetsize)`'s scalar arguments.
/// Pointer validity is checked by the dispatcher, not here.
pub fn validate_rt_sigaction(sig: u64, sigsetsize: u64) -> Result<(), SignalError> {
    if sig < 1 || sig > 64 {
        return Err(SignalError::BadSignal);
    }
    if sig == SIGKILL as u64 || sig == SIGSTOP as u64 {
        return Err(SignalError::Uncatchable);
    }
    if sigsetsize != 8 {
        return Err(SignalError::BadSetSize);
    }
    Ok(())
}

pub fn validate_rt_sigprocmask(how: u64, sigsetsize: u64) -> Result<(), SignalError> {
    if how > SIG_SETMASK as u64 {
        return Err(SignalError::BadHow);
    }
    if sigsetsize != 8 {
        return Err(SignalError::BadSetSize);
    }
    Ok(())
}

pub fn validate_sigaltstack(ss_flags: i32, ss_size: u64) -> Result<(), SignalError> {
    // SS_DISABLE ignores ss_sp/ss_size.  Otherwise the stack must be at least
    // MINSIGSTKSZ and must not set unknown flags.
    if ss_flags == SS_DISABLE {
        return Ok(());
    }
    if ss_flags & !(SS_ONSTACK | SS_AUTODISARM as i32) != 0 {
        return Err(SignalError::BadStack);
    }
    if ss_size < MINSIGSTKSZ {
        return Err(SignalError::BadStack);
    }
    Ok(())
}

/// Linux's `struct siginfo` is 128 bytes on x86_64.  The union is opaque to
/// most code, but the first three 32-bit words are `si_signo`, `si_errno`,
/// `si_code` on every architecture.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SigInfo {
    pub bytes: [u8; 128],
}
const _: () = assert!(core::mem::size_of::<SigInfo>() == 128);

impl SigInfo {
    pub const fn zeroed() -> Self {
        SigInfo { bytes: [0; 128] }
    }

    pub fn set_header(&mut self, signo: i32, errno: i32, code: i32) {
        self.bytes[0..4].copy_from_slice(&signo.to_le_bytes());
        self.bytes[4..8].copy_from_slice(&errno.to_le_bytes());
        self.bytes[8..12].copy_from_slice(&code.to_le_bytes());
    }
}

/// x86_64 `ucontext_t` is 968 bytes.  The kernel only needs the exact
/// offsets when it builds a signal frame; they are listed here so the
/// assembly that stores the register block cannot drift.
pub const UCONTEXT_SIZE: usize = 968;
pub const UCONTEXT_UC_FLAGS: usize = 0;
pub const UCONTEXT_UC_LINK: usize = 8;
pub const UCONTEXT_UC_STACK: usize = 16;
pub const UCONTEXT_UC_MCONTEXT: usize = 40;
pub const UCONTEXT_UC_SIGMASK: usize = 296;
pub const MCONTEXT_SIZE: usize = 256;
/// `gregset_t` is the first member of `mcontext_t` on x86_64.
pub const MCONTEXT_GREGS: usize = 0;
pub const MCONTEXT_FPREGS: usize = 184;
pub const MCONTEXT_RESERVED: usize = 192;
/// Register indices in `gregset_t`: R8..R15, RDI, RSI, RBP, RBX, RDX, RAX,
/// RCX, RSP, RIP, EFL, CSGSFS, ERR, TRAPNO, OLDMASK, CR2.
pub const GREG_R8: usize = 0;
pub const GREG_R9: usize = 1;
pub const GREG_R10: usize = 2;
pub const GREG_R11: usize = 3;
pub const GREG_R12: usize = 4;
pub const GREG_R13: usize = 5;
pub const GREG_R14: usize = 6;
pub const GREG_R15: usize = 7;
pub const GREG_RDI: usize = 8;
pub const GREG_RSI: usize = 9;
pub const GREG_RBP: usize = 10;
pub const GREG_RBX: usize = 11;
pub const GREG_RDX: usize = 12;
pub const GREG_RAX: usize = 13;
pub const GREG_RCX: usize = 14;
pub const GREG_RSP: usize = 15;
pub const GREG_RIP: usize = 16;
pub const GREG_EFL: usize = 17;
pub const GREG_CSGSFS: usize = 18;

/// A signal frame is built below the user's current `%rsp`.  Linux reserves
/// `sizeof(rt_sigframe)` which includes `siginfo`, `ucontext` and the xsave
/// area.  This is a conservative fixed budget until xsave sizing is added.
pub const RT_SIGFRAME_MAX: usize = 4096 + 2688;

/// Return the userspace signal number glibc will report for a kernel number.
pub const fn glibc_signum(kernel_sig: u32) -> u32 {
    if kernel_sig >= SIGRTMIN_KERNEL && kernel_sig < SIGRTMIN_GLIBC {
        // glibc maps kernel 32/33 onto its internal SIGCANCEL/SIGSETXID and
        // does not expose them.  Reporting 0 is preferable to lying.
        0
    } else {
        kernel_sig
    }
}
