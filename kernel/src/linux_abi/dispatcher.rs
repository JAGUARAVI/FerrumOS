//! Generic syscall dispatcher and argument validation.
//!
//! The design separates three concerns that are easy to mix up:
//!
//! 1. **Table lookup** (`numbers`): is this a known x86_64 syscall, and how
//!    many arguments does it take?
//! 2. **ABI validation** (this module): are the pointer/length/fd arguments
//!    structurally valid for the current address space, before the handler
//!    touches any user memory?
//! 3. **Policy/handler** (`LinuxSyscall`): what does FerrumOS actually do?
//!
//! Validation is intentionally conservative but not over-strict: Linux
//! userspace is allowed to pass `NULL` where a length is zero, and `mmap`
//! hints are not dereferenced.  A handler still has to perform its own
//! semantic checks (mapping alignment, `MAP_FIXED` replacement, `CLONE_VM`
//! sharing, and so on).  The validator's job is to make sure a bad pointer
//! becomes `-EFAULT` instead of a kernel page fault.
//!
//! `Errno` is the only error type here.  The dispatcher converts it to the
//! negative `rax` value exactly once, at the boundary.

use crate::linux_abi::abi;
use crate::linux_abi::errno::{self, Errno};

/// Direction of a user-memory access, used by `UserMemory`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    ReadWrite,
}

/// Minimal interface the dispatcher needs from the address-space layer.
///
/// The kernel implementation walks the current task's page tables (the
/// existing `user::read_user`/`copy_to_user` pattern, generalized beyond
/// `USER_BASE`).  The host test implementation uses a `Vec<u8>`.
pub trait UserMemory {
    /// Check that `[addr, addr+len)` is mapped with the requested access.
    /// `len == 0` must succeed for any address that is merely canonical,
    /// matching Linux's treatment of zero-length I/O.
    fn validate_range(&self, addr: u64, len: u64, access: Access) -> Result<(), Errno>;

    /// Copy from user memory.  Must fail with `EFAULT` on an unmapped hole.
    fn read(&self, addr: u64, out: &mut [u8]) -> Result<(), Errno>;

    /// Copy to user memory.  Must fail with `EFAULT` if any page is read-only.
    fn write(&self, addr: u64, data: &[u8]) -> Result<(), Errno>;

    /// Validate a NUL-terminated string and return its length excluding the
    /// NUL.  The default implementation is byte-at-a-time; a kernel can
    /// override it with a word-at-a-time page-safe scanner.
    fn validate_cstr(&self, addr: u64, max: u64) -> Result<u64, Errno> {
        if !is_user_range(addr, 1) {
            return Err(Errno::EFAULT);
        }
        let mut i = 0u64;
        while i < max {
            let mut b = [0u8; 1];
            self.read(addr.wrapping_add(i), &mut b)?;
            if b[0] == 0 {
                return Ok(i);
            }
            i += 1;
        }
        Err(Errno::ENAMETOOLONG)
    }

    /// Validate a NULL-terminated array of user pointers to strings.  Used by
    /// `execve`/`execveat`; returns the number of entries on success.
    fn validate_string_array(&self, addr: u64, max_entries: u64) -> Result<u64, Errno> {
        if addr == 0 || !is_user_range(addr, 8) {
            return Err(Errno::EFAULT);
        }
        let mut i = 0u64;
        while i < max_entries {
            let mut raw = [0u8; 8];
            self.read(addr.wrapping_add(i * 8), &mut raw)?;
            let p = u64::from_le_bytes(raw);
            if p == 0 {
                return Ok(i);
            }
            if !is_user_range(p, 1) {
                return Err(Errno::EFAULT);
            }
            self.validate_cstr(p, abi::PATH_MAX as u64)?;
            i += 1;
        }
        Err(Errno::E2BIG)
    }
}

/// True if `[addr, addr+len)` lies entirely in the lower canonical user half.
#[inline]
pub fn is_user_range(addr: u64, len: u64) -> bool {
    match addr.checked_add(len) {
        None => false,
        Some(end) => addr < abi::TASK_SIZE_MAX && end <= abi::TASK_SIZE_MAX,
    }
}

/// x86_64 canonical-form check (48-bit virtual addresses).  With 5-level
/// paging the user limit is larger, but FerrumOS uses 4-level tables, so
/// accepting the larger form would only hide a latent fault.
#[inline]
pub fn is_canonical(addr: u64) -> bool {
    let sign = (addr >> 47) & 1;
    let high = addr >> 48;
    (sign == 0 && high == 0) || (sign == 1 && high == 0xffff)
}

/// Argument classes used by the static validation table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgType {
    /// Argument is not meaningful for this call.
    Unused,
    /// Arbitrary scalar (flags, mode, pid, clock id, ...).
    Integer,
    /// Signed 32-bit file descriptor; negative values such as `AT_FDCWD` are
    /// allowed for *at() dirfd positions, so this only checks the width.
    Fd,
    /// Non-NULL readable pointer.
    PtrRead,
    /// Non-NULL writable pointer.
    PtrWrite,
    /// Non-NULL readable/writable pointer.
    PtrReadWrite,
    /// NULL or a readable pointer.
    OptionalPtrRead,
    /// NULL or a writable pointer.
    OptionalPtrWrite,
    /// NULL or readable/writable pointer.
    OptionalPtrReadWrite,
    /// An address used as a hint or a result, not dereferenced.  Zero and
    /// unmapped canonical user addresses are valid; only the canonical range
    /// is checked.  Used by `mmap`'s first argument and `mremap`'s new address.
    AddrHint,
    /// A non-NULL page-aligned-or-not user address that must be *within* the
    /// user range but need not be mapped.  Used by `mprotect`/`munmap`-style
    /// calls where Linux returns `ENOMEM` (not `EFAULT`) for an unmapped hole.
    UserAddr,
    /// `{ addr, len }` at this argument: check address+len canonical range but
    /// not present mappings.  The handler walks the page tables.
    UserRange { len_arg: u8 },
    /// NUL-terminated path/string, bounded by `PATH_MAX`.
    CStr,
    /// `{ ptr, len }` pair at this argument; `len_arg` indexes the length.
    BufRead { len_arg: u8 },
    BufWrite { len_arg: u8 },
    BufReadWrite { len_arg: u8 },
    /// Fixed-size read-only structure.
    StructRead { size: u16 },
    /// Fixed-size structure written back to userspace.
    StructWrite { size: u16 },
    /// Fixed-size structure read and written.
    StructReadWrite { size: u16 },
    /// Optional fixed-size structure (NULL allowed).
    OptionalStructRead { size: u16 },
    OptionalStructWrite { size: u16 },
    /// `{ ptr, count }` array; byte length is `count * elem_size`.
    ArrayRead { count_arg: u8, elem_size: u16 },
    ArrayWrite { count_arg: u8, elem_size: u16 },
    ArrayReadWrite { count_arg: u8, elem_size: u16 },
    /// `{ sockaddr *, socklen_t }` pair: checks a 2..=128 byte address.
    Sockaddr { len_arg: u8 },
    /// NULL-terminated `char **` (argv/envp).
    StringArray,
    /// NULL or a NULL-terminated `char **` (for `execve`'s envp).
    OptionalStringArray,
}

/// One syscall's ABI signature for validation.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SyscallSpec {
    pub nr: u16,
    pub name: &'static str,
    pub args: [ArgType; 6],
}

macro_rules! spec {
    ($nr:expr, $name:literal, [$a:expr, $b:expr, $c:expr, $d:expr, $e:expr, $f:expr]) => {
        SyscallSpec {
            nr: $nr,
            name: $name,
            args: [$a, $b, $c, $d, $e, $f],
        }
    };
}

use ArgType::*;

/// Validated signatures.  This is deliberately a subset of `numbers::SYSCALLS`:
/// anything not listed is still `-ENOSYS`, but its arguments are not guessed.
/// The host test asserts every row is present in the number table and sorted.
pub static SPECS: &[SyscallSpec] = &[
    spec!(0, "read", [Fd, BufWrite { len_arg: 2 }, Integer, Unused, Unused, Unused]),
    spec!(1, "write", [Fd, BufRead { len_arg: 2 }, Integer, Unused, Unused, Unused]),
    spec!(2, "open", [CStr, Integer, Integer, Unused, Unused, Unused]),
    spec!(3, "close", [Fd, Unused, Unused, Unused, Unused, Unused]),
    spec!(4, "stat", [CStr, StructWrite { size: 144 }, Unused, Unused, Unused, Unused]),
    spec!(5, "fstat", [Fd, StructWrite { size: 144 }, Unused, Unused, Unused, Unused]),
    spec!(6, "lstat", [CStr, StructWrite { size: 144 }, Unused, Unused, Unused, Unused]),
    spec!(7, "poll", [ArrayReadWrite { count_arg: 1, elem_size: 8 }, Integer, Integer, Unused, Unused, Unused]),
    spec!(8, "lseek", [Fd, Integer, Integer, Unused, Unused, Unused]),
    spec!(9, "mmap", [AddrHint, Integer, Integer, Integer, Fd, Integer]),
    spec!(10, "mprotect", [UserRange { len_arg: 1 }, Integer, Integer, Unused, Unused, Unused]),
    spec!(11, "munmap", [UserRange { len_arg: 1 }, Integer, Unused, Unused, Unused, Unused]),
    spec!(12, "brk", [Integer, Unused, Unused, Unused, Unused, Unused]),
    spec!(13, "rt_sigaction", [Integer, OptionalStructRead { size: 32 }, OptionalStructWrite { size: 32 }, Integer, Unused, Unused]),
    spec!(14, "rt_sigprocmask", [Integer, OptionalStructRead { size: 8 }, OptionalStructWrite { size: 8 }, Integer, Unused, Unused]),
    spec!(15, "rt_sigreturn", [Unused, Unused, Unused, Unused, Unused, Unused]),
    spec!(16, "ioctl", [Fd, Integer, PtrReadWrite, Unused, Unused, Unused]),
    spec!(17, "pread64", [Fd, BufWrite { len_arg: 2 }, Integer, Integer, Unused, Unused]),
    spec!(18, "pwrite64", [Fd, BufRead { len_arg: 2 }, Integer, Integer, Unused, Unused]),
    spec!(19, "readv", [Fd, ArrayWrite { count_arg: 2, elem_size: 16 }, Integer, Unused, Unused, Unused]),
    spec!(20, "writev", [Fd, ArrayRead { count_arg: 2, elem_size: 16 }, Integer, Unused, Unused, Unused]),
    spec!(21, "access", [CStr, Integer, Unused, Unused, Unused, Unused]),
    spec!(22, "pipe", [StructWrite { size: 8 }, Unused, Unused, Unused, Unused, Unused]),
    spec!(25, "mremap", [UserAddr, Integer, Integer, Integer, AddrHint, Unused]),
    spec!(28, "madvise", [UserRange { len_arg: 1 }, Integer, Integer, Unused, Unused, Unused]),
    spec!(32, "dup", [Fd, Unused, Unused, Unused, Unused, Unused]),
    spec!(33, "dup2", [Fd, Fd, Unused, Unused, Unused, Unused]),
    spec!(35, "nanosleep", [StructRead { size: 16 }, OptionalStructWrite { size: 16 }, Unused, Unused, Unused, Unused]),
    spec!(39, "getpid", [Unused, Unused, Unused, Unused, Unused, Unused]),
    spec!(41, "socket", [Integer, Integer, Integer, Unused, Unused, Unused]),
    spec!(42, "connect", [Fd, Sockaddr { len_arg: 2 }, Integer, Unused, Unused, Unused]),
    spec!(43, "accept", [Fd, OptionalStructWrite { size: 16 }, OptionalPtrWrite, Unused, Unused, Unused]),
    spec!(44, "sendto", [Fd, BufRead { len_arg: 2 }, Integer, Integer, Sockaddr { len_arg: 5 }, Integer]),
    spec!(45, "recvfrom", [Fd, BufWrite { len_arg: 2 }, Integer, Integer, OptionalStructWrite { size: 16 }, OptionalPtrWrite]),
    spec!(46, "sendmsg", [Fd, StructRead { size: 56 }, Integer, Unused, Unused, Unused]),
    spec!(47, "recvmsg", [Fd, StructReadWrite { size: 56 }, Integer, Unused, Unused, Unused]),
    spec!(48, "shutdown", [Fd, Integer, Unused, Unused, Unused, Unused]),
    spec!(49, "bind", [Fd, Sockaddr { len_arg: 2 }, Integer, Unused, Unused, Unused]),
    spec!(50, "listen", [Fd, Integer, Unused, Unused, Unused, Unused]),
    spec!(51, "getsockname", [Fd, OptionalStructWrite { size: 16 }, OptionalPtrWrite, Unused, Unused, Unused]),
    spec!(52, "getpeername", [Fd, OptionalStructWrite { size: 16 }, OptionalPtrWrite, Unused, Unused, Unused]),
    spec!(53, "socketpair", [Integer, Integer, Integer, StructWrite { size: 8 }, Unused, Unused]),
    spec!(54, "setsockopt", [Fd, Integer, Integer, BufRead { len_arg: 4 }, Integer, Unused]),
    spec!(55, "getsockopt", [Fd, Integer, Integer, PtrWrite, PtrReadWrite, Unused]),
    spec!(56, "clone", [Integer, OptionalPtrWrite, OptionalPtrWrite, OptionalPtrWrite, Integer, Unused]),
    spec!(59, "execve", [CStr, OptionalStringArray, OptionalStringArray, Unused, Unused, Unused]),
    spec!(60, "exit", [Integer, Unused, Unused, Unused, Unused, Unused]),
    spec!(61, "wait4", [Fd, OptionalPtrWrite, Integer, OptionalStructRead { size: 16 }, Unused, Unused]),
    spec!(62, "kill", [Integer, Integer, Unused, Unused, Unused, Unused]),
    spec!(63, "uname", [StructWrite { size: 390 }, Unused, Unused, Unused, Unused, Unused]),
    spec!(72, "fcntl", [Fd, Integer, Integer, Unused, Unused, Unused]),
    spec!(79, "getcwd", [BufWrite { len_arg: 1 }, Integer, Unused, Unused, Unused, Unused]),
    spec!(80, "chdir", [CStr, Unused, Unused, Unused, Unused, Unused]),
    spec!(82, "rename", [CStr, CStr, Unused, Unused, Unused, Unused]),
    spec!(83, "mkdir", [CStr, Integer, Unused, Unused, Unused, Unused]),
    spec!(84, "rmdir", [CStr, Unused, Unused, Unused, Unused, Unused]),
    spec!(85, "creat", [CStr, Integer, Unused, Unused, Unused, Unused]),
    spec!(87, "unlink", [CStr, Unused, Unused, Unused, Unused, Unused]),
    spec!(89, "readlink", [CStr, BufWrite { len_arg: 2 }, Integer, Unused, Unused, Unused]),
    spec!(95, "umask", [Integer, Unused, Unused, Unused, Unused, Unused]),
    spec!(96, "gettimeofday", [OptionalStructWrite { size: 16 }, OptionalPtrWrite, Unused, Unused, Unused, Unused]),
    spec!(97, "getrlimit", [Integer, StructWrite { size: 16 }, Unused, Unused, Unused, Unused]),
    spec!(99, "sysinfo", [StructWrite { size: 112 }, Unused, Unused, Unused, Unused, Unused]),
    spec!(102, "getuid", [Unused, Unused, Unused, Unused, Unused, Unused]),
    spec!(104, "getgid", [Unused, Unused, Unused, Unused, Unused, Unused]),
    spec!(107, "geteuid", [Unused, Unused, Unused, Unused, Unused, Unused]),
    spec!(108, "getegid", [Unused, Unused, Unused, Unused, Unused, Unused]),
    spec!(110, "getppid", [Unused, Unused, Unused, Unused, Unused, Unused]),
    spec!(112, "setsid", [Unused, Unused, Unused, Unused, Unused, Unused]),
    spec!(129, "rt_sigqueueinfo", [Integer, Integer, StructRead { size: 128 }, Unused, Unused, Unused]),
    spec!(130, "rt_sigsuspend", [StructRead { size: 8 }, Integer, Unused, Unused, Unused, Unused]),
    spec!(131, "sigaltstack", [OptionalStructRead { size: 24 }, OptionalStructWrite { size: 24 }, Unused, Unused, Unused, Unused]),
    spec!(157, "prctl", [Integer, Integer, Integer, Integer, Integer, Unused]),
    spec!(158, "arch_prctl", [Integer, Integer, Unused, Unused, Unused, Unused]),
    spec!(160, "setrlimit", [Integer, StructRead { size: 16 }, Unused, Unused, Unused, Unused]),
    spec!(186, "gettid", [Unused, Unused, Unused, Unused, Unused, Unused]),
    spec!(201, "time", [OptionalPtrWrite, Unused, Unused, Unused, Unused, Unused]),
    spec!(202, "futex", [PtrReadWrite, Integer, Integer, OptionalPtrRead, OptionalPtrRead, Integer]),
    spec!(203, "sched_setaffinity", [Integer, Integer, BufRead { len_arg: 1 }, Unused, Unused, Unused]),
    spec!(204, "sched_getaffinity", [Integer, Integer, BufWrite { len_arg: 1 }, Unused, Unused, Unused]),
    spec!(205, "set_thread_area", [OptionalPtrWrite, Unused, Unused, Unused, Unused, Unused]),
    spec!(211, "get_thread_area", [OptionalPtrWrite, Unused, Unused, Unused, Unused, Unused]),
    spec!(213, "epoll_create", [Integer, Unused, Unused, Unused, Unused, Unused]),
    spec!(217, "getdents64", [Fd, BufWrite { len_arg: 2 }, Integer, Unused, Unused, Unused]),
    spec!(218, "set_tid_address", [OptionalPtrWrite, Unused, Unused, Unused, Unused, Unused]),
    spec!(219, "restart_syscall", [Unused, Unused, Unused, Unused, Unused, Unused]),
    spec!(228, "clock_gettime", [Integer, StructWrite { size: 16 }, Unused, Unused, Unused, Unused]),
    spec!(229, "clock_getres", [Integer, OptionalStructWrite { size: 16 }, Unused, Unused, Unused, Unused]),
    spec!(230, "clock_nanosleep", [Integer, Integer, StructRead { size: 16 }, OptionalStructWrite { size: 16 }, Unused, Unused]),
    spec!(231, "exit_group", [Integer, Unused, Unused, Unused, Unused, Unused]),
    spec!(232, "epoll_wait", [Fd, ArrayWrite { count_arg: 2, elem_size: 12 }, Integer, Integer, Unused, Unused]),
    spec!(233, "epoll_ctl", [Fd, Integer, Fd, OptionalStructRead { size: 12 }, Unused, Unused]),
    spec!(234, "tgkill", [Integer, Integer, Integer, Unused, Unused, Unused]),
    spec!(257, "openat", [Fd, CStr, Integer, Integer, Unused, Unused]),
    spec!(258, "mkdirat", [Fd, CStr, Integer, Unused, Unused, Unused]),
    spec!(260, "fchownat", [Fd, CStr, Integer, Integer, Integer, Unused]),
    spec!(262, "newfstatat", [Fd, CStr, StructWrite { size: 144 }, Integer, Unused, Unused]),
    spec!(263, "unlinkat", [Fd, CStr, Integer, Unused, Unused, Unused]),
    spec!(264, "renameat", [Fd, CStr, Fd, CStr, Unused, Unused]),
    spec!(267, "readlinkat", [Fd, CStr, BufWrite { len_arg: 3 }, Integer, Unused, Unused]),
    spec!(268, "fchmodat", [Fd, CStr, Integer, Unused, Unused, Unused]),
    spec!(270, "pselect6", [Integer, OptionalPtrReadWrite, OptionalPtrReadWrite, OptionalPtrReadWrite, OptionalStructRead { size: 16 }, OptionalStructRead { size: 16 }]),
    spec!(271, "ppoll", [ArrayReadWrite { count_arg: 1, elem_size: 8 }, Integer, OptionalStructRead { size: 16 }, OptionalStructRead { size: 8 }, Integer, Unused]),
    spec!(273, "set_robust_list", [StructRead { size: 24 }, Integer, Unused, Unused, Unused, Unused]),
    spec!(274, "get_robust_list", [Fd, PtrWrite, PtrWrite, Unused, Unused, Unused]),
    spec!(280, "utimensat", [Fd, CStr, OptionalStructRead { size: 32 }, Integer, Unused, Unused]),
    spec!(281, "epoll_pwait", [Fd, ArrayWrite { count_arg: 2, elem_size: 12 }, Integer, Integer, OptionalStructRead { size: 8 }, Integer]),
    spec!(283, "timerfd_create", [Integer, Integer, Unused, Unused, Unused, Unused]),
    spec!(284, "eventfd", [Integer, Unused, Unused, Unused, Unused, Unused]),
    spec!(285, "fallocate", [Fd, Integer, Integer, Integer, Unused, Unused]),
    spec!(286, "timerfd_settime", [Fd, Integer, StructRead { size: 32 }, OptionalStructWrite { size: 32 }, Unused, Unused]),
    spec!(287, "timerfd_gettime", [Fd, StructWrite { size: 32 }, Unused, Unused, Unused, Unused]),
    spec!(288, "accept4", [Fd, OptionalStructWrite { size: 16 }, OptionalPtrWrite, Integer, Unused, Unused]),
    spec!(289, "signalfd4", [Fd, OptionalStructRead { size: 8 }, Integer, Integer, Unused, Unused]),
    spec!(290, "eventfd2", [Integer, Integer, Unused, Unused, Unused, Unused]),
    spec!(291, "epoll_create1", [Integer, Unused, Unused, Unused, Unused, Unused]),
    spec!(292, "dup3", [Fd, Fd, Integer, Unused, Unused, Unused]),
    spec!(293, "pipe2", [StructWrite { size: 8 }, Integer, Unused, Unused, Unused, Unused]),
    spec!(294, "inotify_init1", [Integer, Unused, Unused, Unused, Unused, Unused]),
    spec!(295, "preadv", [Fd, ArrayWrite { count_arg: 2, elem_size: 16 }, Integer, Integer, Unused, Unused]),
    spec!(296, "pwritev", [Fd, ArrayRead { count_arg: 2, elem_size: 16 }, Integer, Integer, Unused, Unused]),
    spec!(302, "prlimit64", [Integer, Integer, OptionalStructRead { size: 16 }, OptionalStructWrite { size: 16 }, Unused, Unused]),
    spec!(307, "sendmmsg", [Fd, ArrayReadWrite { count_arg: 2, elem_size: 56 }, Integer, Integer, Unused, Unused]),
    spec!(309, "getcpu", [OptionalPtrWrite, OptionalPtrWrite, OptionalPtrWrite, Unused, Unused, Unused]),
    spec!(318, "getrandom", [BufWrite { len_arg: 1 }, Integer, Integer, Unused, Unused, Unused]),
    spec!(319, "memfd_create", [CStr, Integer, Unused, Unused, Unused, Unused]),
    spec!(322, "execveat", [Fd, CStr, OptionalStringArray, OptionalStringArray, Integer, Unused]),
    spec!(324, "membarrier", [Integer, Integer, Integer, Unused, Unused, Unused]),
    spec!(325, "mlock2", [UserRange { len_arg: 1 }, Integer, Integer, Unused, Unused, Unused]),
    spec!(326, "copy_file_range", [Fd, OptionalPtrReadWrite, Fd, OptionalPtrReadWrite, Integer, Integer]),
    spec!(332, "statx", [Fd, CStr, Integer, Integer, StructWrite { size: 256 }, Unused]),
    spec!(334, "rseq", [StructReadWrite { size: 32 }, Integer, Integer, Integer, Unused, Unused]),
    spec!(435, "clone3", [PtrRead, Integer, Unused, Unused, Unused, Unused]),
    spec!(436, "close_range", [Integer, Integer, Integer, Unused, Unused, Unused]),
    spec!(437, "openat2", [Fd, CStr, PtrReadWrite, Integer, Unused, Unused]),
    spec!(439, "faccessat2", [Fd, CStr, Integer, Integer, Unused, Unused]),
    spec!(452, "fchmodat2", [Fd, CStr, Integer, Integer, Unused, Unused]),
];

/// Look up a validated signature.  Returns `None` for a known syscall that we
/// deliberately do not implement yet, and for unknown numbers.
pub fn spec(nr: u64) -> Option<&'static SyscallSpec> {
    if nr > u16::MAX as u64 {
        return None;
    }
    let nr = nr as u16;
    let mut lo = 0usize;
    let mut hi = SPECS.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        let row = &SPECS[mid];
        if row.nr == nr {
            return Some(row);
        }
        if row.nr < nr {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    None
}

/// Check the machine-word arguments against the signature before dispatch.
pub fn validate_args<M: UserMemory + ?Sized>(
    spec: &SyscallSpec,
    args: [u64; 6],
    mem: &M,
) -> Result<(), Errno> {
    for (i, kind) in spec.args.iter().enumerate() {
        let v = args[i];
        match *kind {
            ArgType::Unused | ArgType::Integer => {}
            ArgType::Fd => {
                // Accept both sign-extended and zero-extended 32-bit values.
                // glibc's prototypes use `int`, but assembly callers differ.
                let fits_u32 = (v as u32) as u64 == v;
                let fits_i32 = (v as i32) as i64 == v as i64;
                if !fits_u32 && !fits_i32 {
                    return Err(Errno::EINVAL);
                }
            }
            ArgType::PtrRead | ArgType::PtrReadWrite => {
                if v == 0 || !is_user_range(v, 1) {
                    return Err(Errno::EFAULT);
                }
                mem.validate_range(v, 1, Access::Read)?;
            }
            ArgType::PtrWrite => {
                if v == 0 || !is_user_range(v, 1) {
                    return Err(Errno::EFAULT);
                }
                mem.validate_range(v, 1, Access::Write)?;
            }
            ArgType::OptionalPtrRead | ArgType::OptionalPtrReadWrite => {
                if v != 0 {
                    if !is_user_range(v, 1) {
                        return Err(Errno::EFAULT);
                    }
                    mem.validate_range(v, 1, Access::Read)?;
                }
            }
            ArgType::OptionalPtrWrite => {
                if v != 0 {
                    if !is_user_range(v, 1) {
                        return Err(Errno::EFAULT);
                    }
                    mem.validate_range(v, 1, Access::Write)?;
                }
            }
            ArgType::AddrHint => {
                // `mmap`/`mremap` hints are not dereferenced.  A non-zero hint
                // only has to be a canonical user address; an unmapped hint is
                // perfectly legal (Linux may choose a different address).
                if v != 0 && !is_user_range(v, 0) {
                    return Err(Errno::EINVAL);
                }
            }
            ArgType::UserAddr => {
                // Unmapped holes are the handler's `ENOMEM`/`EINVAL`; this is
                // only the structural address check.
                if v == 0 || !is_canonical(v) || v >= abi::TASK_SIZE_MAX {
                    return Err(Errno::EINVAL);
                }
            }
            ArgType::UserRange { len_arg } => {
                let len = args[len_arg as usize];
                if v == 0 || !is_canonical(v) || !is_user_range(v, len) {
                    return Err(Errno::EINVAL);
                }
            }
            ArgType::CStr => {
                if v == 0 || !is_user_range(v, 1) {
                    return Err(Errno::EFAULT);
                }
                mem.validate_cstr(v, abi::PATH_MAX as u64)?;
            }
            ArgType::BufRead { len_arg } => {
                let len = args[len_arg as usize];
                if len == 0 && v == 0 {
                    // Linux permits a NULL buffer with a zero count.
                    continue;
                }
                // Linux clamps the count to MAX_RW_COUNT before touching
                // memory, so a huge count with a valid start is not EFAULT.
                let check = len.min(abi::MAX_RW_COUNT);
                if v == 0 || !is_user_range(v, check) {
                    return Err(Errno::EFAULT);
                }
                mem.validate_range(v, check, Access::Read)?;
            }
            ArgType::BufWrite { len_arg } => {
                let len = args[len_arg as usize];
                if len == 0 && v == 0 {
                    continue;
                }
                let check = len.min(abi::MAX_RW_COUNT);
                if v == 0 || !is_user_range(v, check) {
                    return Err(Errno::EFAULT);
                }
                mem.validate_range(v, check, Access::Write)?;
            }
            ArgType::BufReadWrite { len_arg } => {
                let len = args[len_arg as usize];
                if len == 0 && v == 0 {
                    continue;
                }
                let check = len.min(abi::MAX_RW_COUNT);
                if v == 0 || !is_user_range(v, check) {
                    return Err(Errno::EFAULT);
                }
                mem.validate_range(v, check, Access::ReadWrite)?;
            }
            ArgType::StructRead { size } => {
                if v == 0 || !is_user_range(v, size as u64) {
                    return Err(Errno::EFAULT);
                }
                mem.validate_range(v, size as u64, Access::Read)?;
            }
            ArgType::StructWrite { size } => {
                if v == 0 || !is_user_range(v, size as u64) {
                    return Err(Errno::EFAULT);
                }
                mem.validate_range(v, size as u64, Access::Write)?;
            }
            ArgType::StructReadWrite { size } => {
                if v == 0 || !is_user_range(v, size as u64) {
                    return Err(Errno::EFAULT);
                }
                mem.validate_range(v, size as u64, Access::ReadWrite)?;
            }
            ArgType::OptionalStructRead { size } => {
                if v != 0 {
                    if !is_user_range(v, size as u64) {
                        return Err(Errno::EFAULT);
                    }
                    mem.validate_range(v, size as u64, Access::Read)?;
                }
            }
            ArgType::OptionalStructWrite { size } => {
                if v != 0 {
                    if !is_user_range(v, size as u64) {
                        return Err(Errno::EFAULT);
                    }
                    mem.validate_range(v, size as u64, Access::Write)?;
                }
            }
            ArgType::ArrayRead {
                count_arg,
                elem_size,
            } => {
                let count = args[count_arg as usize];
                let Some(len) = count.checked_mul(elem_size as u64) else {
                    return Err(Errno::EFAULT);
                };
                if len == 0 && v == 0 {
                    continue;
                }
                if v == 0 || !is_user_range(v, len) {
                    return Err(Errno::EFAULT);
                }
                mem.validate_range(v, len, Access::Read)?;
            }
            ArgType::ArrayWrite {
                count_arg,
                elem_size,
            } => {
                let count = args[count_arg as usize];
                let Some(len) = count.checked_mul(elem_size as u64) else {
                    return Err(Errno::EFAULT);
                };
                if len == 0 && v == 0 {
                    continue;
                }
                if v == 0 || !is_user_range(v, len) {
                    return Err(Errno::EFAULT);
                }
                mem.validate_range(v, len, Access::Write)?;
            }
            ArgType::ArrayReadWrite {
                count_arg,
                elem_size,
            } => {
                let count = args[count_arg as usize];
                let Some(len) = count.checked_mul(elem_size as u64) else {
                    return Err(Errno::EFAULT);
                };
                if len == 0 && v == 0 {
                    continue;
                }
                if v == 0 || !is_user_range(v, len) {
                    return Err(Errno::EFAULT);
                }
                mem.validate_range(v, len, Access::ReadWrite)?;
            }
            ArgType::Sockaddr { len_arg } => {
                let len = args[len_arg as usize];
                if len < 2 || len > 128 {
                    return Err(Errno::EINVAL);
                }
                if v == 0 || !is_user_range(v, len) {
                    return Err(Errno::EFAULT);
                }
                mem.validate_range(v, len, Access::Read)?;
            }
            ArgType::StringArray => {
                if v == 0 {
                    return Err(Errno::EFAULT);
                }
                mem.validate_string_array(v, 65536)?;
            }
            ArgType::OptionalStringArray => {
                if v != 0 {
                    mem.validate_string_array(v, 65536)?;
                }
            }
        }
    }
    Ok(())
}

/// The kernel side of the ABI.  A FerrumOS implementation of this trait is
/// expected to live in a `linux_abi::handlers` submodule and translate each
/// call into the existing VFS/scheduler/memory primitives.
///
/// `nr` has already been through `spec()` and `validate_args()`.  Handlers
/// must still not trust semantic values (fd ranges, mapping flags, signal
/// numbers, clone flags, ...).
pub trait LinuxSyscall {
    fn syscall(&mut self, nr: u32, args: [u64; 6]) -> Result<i64, Errno>;
}

/// Full dispatch: table lookup, structural validation, handler, errno
/// conversion.  This is the only function that should write to the trap
/// frame's `rax`.
pub fn dispatch<H: LinuxSyscall + ?Sized, M: UserMemory + ?Sized>(
    handler: &mut H,
    mem: &M,
    nr: u64,
    args: [u64; 6],
) -> i64 {
    let Some(sig) = spec(nr) else {
        // A syscall present in the number table but not implemented is still
        // ENOSYS.  Returning ENOSYS lets glibc and Rust std probe features
        // safely.
        return errno::ENOSYS_RAX;
    };
    if let Err(e) = validate_args(sig, args, mem) {
        return e.as_i64();
    }
    match handler.syscall(nr as u32, args) {
        Ok(v) => v,
        Err(e) => e.as_i64(),
    }
}

/// Register snapshot at the syscall boundary.  The x86_64 Linux ABI passes
/// arguments in `rdi, rsi, rdx, r10, r8, r9` and returns in `rax`; `rcx` and
/// `r11` are clobbered by the `syscall` instruction and must be restored by
/// the entry stub before returning to userspace.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LinuxRegs {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub rbp: u64,
    pub rbx: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rax: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub orig_rax: u64,
    pub rip: u64,
    pub cs: u64,
    pub eflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

impl LinuxRegs {
    #[inline]
    pub fn args(&self) -> [u64; 6] {
        [self.rdi, self.rsi, self.rdx, self.r10, self.r8, self.r9]
    }

    #[inline]
    pub fn set_result(&mut self, value: i64) {
        self.rax = value as u64;
    }
}

/// A `LinuxSyscall` implementation that simply records the last call.  Useful
/// for the host harness and for integration bring-up before a handler exists.
#[derive(Clone, Copy, Debug, Default)]
pub struct RecordingHandler {
    pub last_nr: u32,
    pub last_args: [u64; 6],
    pub result: i64,
}

impl LinuxSyscall for RecordingHandler {
    fn syscall(&mut self, nr: u32, args: [u64; 6]) -> Result<i64, Errno> {
        self.last_nr = nr;
        self.last_args = args;
        Ok(self.result)
    }
}
