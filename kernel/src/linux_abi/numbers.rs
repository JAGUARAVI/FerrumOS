//! Linux x86_64 system-call numbers and names.
//!
//! The table is a snapshot of the x86_64 (not x32, not i386) syscall ABI,
//! extended through Linux 7.3: `0..=336` are the classic table (`335`
//! `uretprobe`, `336` `uprobe`); `424..=472` are the post-5.0 additions
//! (`467` `open_tree_attr`, `468`/`469` `file_getattr`/`file_setattr`, `470`
//! `listns`, `471` `rseq_slice_yield`, `472` `fchroot`).  `337..=423` are
//! unassigned.
//!
//! A syscall shim must never invent numbers.  When glibc calls an unknown
//! number it expects `-ENOSYS` and falls back; returning `-EINVAL` instead
//! breaks feature probing.

/// One row of the x86_64 syscall table.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyscallInfo {
    pub nr: u16,
    pub name: &'static str,
    /// Number of meaningful arguments, 0..=6.  This is the prototype arity,
    /// not a promise that every pointer is dereferenced (for example
    /// `mmap`'s first argument may be NULL or a hint).
    pub nargs: u8,
}

macro_rules! sc {
    ($nr:expr, $name:literal, $n:expr) => {
        SyscallInfo {
            nr: $nr,
            name: $name,
            nargs: $n,
        }
    };
}

/// x86_64 Linux syscall table.  Kept sorted by number; the host test asserts
/// this so a careless insertion cannot silently corrupt lookup.
pub static SYSCALLS: &[SyscallInfo] = &[
    sc!(0, "read", 3),
    sc!(1, "write", 3),
    sc!(2, "open", 3),
    sc!(3, "close", 1),
    sc!(4, "stat", 2),
    sc!(5, "fstat", 2),
    sc!(6, "lstat", 2),
    sc!(7, "poll", 3),
    sc!(8, "lseek", 3),
    sc!(9, "mmap", 6),
    sc!(10, "mprotect", 3),
    sc!(11, "munmap", 2),
    sc!(12, "brk", 1),
    sc!(13, "rt_sigaction", 4),
    sc!(14, "rt_sigprocmask", 4),
    sc!(15, "rt_sigreturn", 0),
    sc!(16, "ioctl", 3),
    sc!(17, "pread64", 4),
    sc!(18, "pwrite64", 4),
    sc!(19, "readv", 3),
    sc!(20, "writev", 3),
    sc!(21, "access", 2),
    sc!(22, "pipe", 1),
    sc!(23, "select", 5),
    sc!(24, "sched_yield", 0),
    sc!(25, "mremap", 5),
    sc!(26, "msync", 3),
    sc!(27, "mincore", 3),
    sc!(28, "madvise", 3),
    sc!(29, "shmget", 3),
    sc!(30, "shmat", 3),
    sc!(31, "shmctl", 3),
    sc!(32, "dup", 1),
    sc!(33, "dup2", 2),
    sc!(34, "pause", 0),
    sc!(35, "nanosleep", 2),
    sc!(36, "getitimer", 2),
    sc!(37, "alarm", 1),
    sc!(38, "setitimer", 3),
    sc!(39, "getpid", 0),
    sc!(40, "sendfile", 4),
    sc!(41, "socket", 3),
    sc!(42, "connect", 3),
    sc!(43, "accept", 3),
    sc!(44, "sendto", 6),
    sc!(45, "recvfrom", 6),
    sc!(46, "sendmsg", 3),
    sc!(47, "recvmsg", 3),
    sc!(48, "shutdown", 2),
    sc!(49, "bind", 3),
    sc!(50, "listen", 2),
    sc!(51, "getsockname", 3),
    sc!(52, "getpeername", 3),
    sc!(53, "socketpair", 4),
    sc!(54, "setsockopt", 5),
    sc!(55, "getsockopt", 5),
    sc!(56, "clone", 5),
    sc!(57, "fork", 0),
    sc!(58, "vfork", 0),
    sc!(59, "execve", 3),
    sc!(60, "exit", 1),
    sc!(61, "wait4", 4),
    sc!(62, "kill", 2),
    sc!(63, "uname", 1),
    sc!(64, "semget", 3),
    sc!(65, "semop", 3),
    sc!(66, "semctl", 4),
    sc!(67, "shmdt", 1),
    sc!(68, "msgget", 2),
    sc!(69, "msgsnd", 4),
    sc!(70, "msgrcv", 5),
    sc!(71, "msgctl", 3),
    sc!(72, "fcntl", 3),
    sc!(73, "flock", 2),
    sc!(74, "fsync", 1),
    sc!(75, "fdatasync", 1),
    sc!(76, "truncate", 2),
    sc!(77, "ftruncate", 2),
    sc!(78, "getdents", 3),
    sc!(79, "getcwd", 2),
    sc!(80, "chdir", 1),
    sc!(81, "fchdir", 1),
    sc!(82, "rename", 2),
    sc!(83, "mkdir", 2),
    sc!(84, "rmdir", 1),
    sc!(85, "creat", 2),
    sc!(86, "link", 2),
    sc!(87, "unlink", 1),
    sc!(88, "symlink", 2),
    sc!(89, "readlink", 3),
    sc!(90, "chmod", 2),
    sc!(91, "fchmod", 2),
    sc!(92, "chown", 3),
    sc!(93, "fchown", 3),
    sc!(94, "lchown", 3),
    sc!(95, "umask", 1),
    sc!(96, "gettimeofday", 2),
    sc!(97, "getrlimit", 2),
    sc!(98, "getrusage", 2),
    sc!(99, "sysinfo", 1),
    sc!(100, "times", 1),
    sc!(101, "ptrace", 4),
    sc!(102, "getuid", 0),
    sc!(103, "syslog", 3),
    sc!(104, "getgid", 0),
    sc!(105, "setuid", 1),
    sc!(106, "setgid", 1),
    sc!(107, "geteuid", 0),
    sc!(108, "getegid", 0),
    sc!(109, "setpgid", 2),
    sc!(110, "getppid", 0),
    sc!(111, "getpgrp", 0),
    sc!(112, "setsid", 0),
    sc!(113, "setreuid", 2),
    sc!(114, "setregid", 2),
    sc!(115, "getgroups", 2),
    sc!(116, "setgroups", 2),
    sc!(117, "setresuid", 3),
    sc!(118, "getresuid", 3),
    sc!(119, "setresgid", 3),
    sc!(120, "getresgid", 3),
    sc!(121, "getpgid", 1),
    sc!(122, "setfsuid", 1),
    sc!(123, "setfsgid", 1),
    sc!(124, "getsid", 1),
    sc!(125, "capget", 2),
    sc!(126, "capset", 2),
    sc!(127, "rt_sigpending", 2),
    sc!(128, "rt_sigtimedwait", 4),
    sc!(129, "rt_sigqueueinfo", 3),
    sc!(130, "rt_sigsuspend", 2),
    sc!(131, "sigaltstack", 2),
    sc!(132, "utime", 2),
    sc!(133, "mknod", 3),
    sc!(134, "uselib", 1),
    sc!(135, "personality", 1),
    sc!(136, "ustat", 2),
    sc!(137, "statfs", 2),
    sc!(138, "fstatfs", 2),
    sc!(139, "sysfs", 1),
    sc!(140, "getpriority", 2),
    sc!(141, "setpriority", 3),
    sc!(142, "sched_setparam", 2),
    sc!(143, "sched_getparam", 2),
    sc!(144, "sched_setscheduler", 3),
    sc!(145, "sched_getscheduler", 1),
    sc!(146, "sched_get_priority_max", 1),
    sc!(147, "sched_get_priority_min", 1),
    sc!(148, "sched_rr_get_interval", 2),
    sc!(149, "mlock", 2),
    sc!(150, "munlock", 2),
    sc!(151, "mlockall", 1),
    sc!(152, "munlockall", 0),
    sc!(153, "vhangup", 0),
    sc!(154, "modify_ldt", 2),
    sc!(155, "pivot_root", 2),
    sc!(156, "_sysctl", 1),
    sc!(157, "prctl", 5),
    sc!(158, "arch_prctl", 2),
    sc!(159, "adjtimex", 1),
    sc!(160, "setrlimit", 2),
    sc!(161, "chroot", 1),
    sc!(162, "sync", 0),
    sc!(163, "acct", 1),
    sc!(164, "settimeofday", 2),
    sc!(165, "mount", 5),
    sc!(166, "umount2", 2),
    sc!(167, "swapon", 2),
    sc!(168, "swapoff", 1),
    sc!(169, "reboot", 4),
    sc!(170, "sethostname", 2),
    sc!(171, "setdomainname", 2),
    sc!(172, "iopl", 1),
    sc!(173, "ioperm", 3),
    sc!(174, "create_module", 2),
    sc!(175, "init_module", 3),
    sc!(176, "delete_module", 2),
    sc!(177, "get_kernel_syms", 1),
    sc!(178, "query_module", 5),
    sc!(179, "quotactl", 4),
    sc!(180, "nfsservctl", 3),
    sc!(181, "getpmsg", 5),
    sc!(182, "putpmsg", 5),
    sc!(183, "afs_syscall", 5),
    sc!(184, "tuxcall", 3),
    sc!(185, "security", 3),
    sc!(186, "gettid", 0),
    sc!(187, "readahead", 4),
    sc!(188, "setxattr", 5),
    sc!(189, "lsetxattr", 5),
    sc!(190, "fsetxattr", 5),
    sc!(191, "getxattr", 4),
    sc!(192, "lgetxattr", 4),
    sc!(193, "fgetxattr", 4),
    sc!(194, "listxattr", 3),
    sc!(195, "llistxattr", 3),
    sc!(196, "flistxattr", 3),
    sc!(197, "removexattr", 2),
    sc!(198, "lremovexattr", 2),
    sc!(199, "fremovexattr", 2),
    sc!(200, "tkill", 2),
    sc!(201, "time", 1),
    sc!(202, "futex", 6),
    sc!(203, "sched_setaffinity", 3),
    sc!(204, "sched_getaffinity", 3),
    sc!(205, "set_thread_area", 1),
    sc!(206, "io_setup", 2),
    sc!(207, "io_destroy", 1),
    sc!(208, "io_getevents", 5),
    sc!(209, "io_submit", 3),
    sc!(210, "io_cancel", 3),
    sc!(211, "get_thread_area", 1),
    sc!(212, "lookup_dcookie", 3),
    sc!(213, "epoll_create", 1),
    sc!(214, "epoll_ctl_old", 4),
    sc!(215, "epoll_wait_old", 4),
    sc!(216, "remap_file_pages", 5),
    sc!(217, "getdents64", 3),
    sc!(218, "set_tid_address", 1),
    sc!(219, "restart_syscall", 0),
    sc!(220, "semtimedop", 4),
    sc!(221, "fadvise64", 4),
    sc!(222, "timer_create", 3),
    sc!(223, "timer_settime", 4),
    sc!(224, "timer_gettime", 2),
    sc!(225, "timer_getoverrun", 1),
    sc!(226, "timer_delete", 1),
    sc!(227, "clock_settime", 2),
    sc!(228, "clock_gettime", 2),
    sc!(229, "clock_getres", 2),
    sc!(230, "clock_nanosleep", 4),
    sc!(231, "exit_group", 1),
    sc!(232, "epoll_wait", 4),
    sc!(233, "epoll_ctl", 4),
    sc!(234, "tgkill", 3),
    sc!(235, "utimes", 2),
    sc!(236, "vserver", 0),
    sc!(237, "mbind", 6),
    sc!(238, "set_mempolicy", 3),
    sc!(239, "get_mempolicy", 5),
    sc!(240, "mq_open", 4),
    sc!(241, "mq_unlink", 1),
    sc!(242, "mq_timedsend", 5),
    sc!(243, "mq_timedreceive", 5),
    sc!(244, "mq_notify", 2),
    sc!(245, "mq_getsetattr", 3),
    sc!(246, "kexec_load", 4),
    sc!(247, "waitid", 4),
    sc!(248, "add_key", 5),
    sc!(249, "request_key", 4),
    sc!(250, "keyctl", 5),
    sc!(251, "ioprio_set", 3),
    sc!(252, "ioprio_get", 2),
    sc!(253, "inotify_init", 0),
    sc!(254, "inotify_add_watch", 3),
    sc!(255, "inotify_rm_watch", 2),
    sc!(256, "migrate_pages", 4),
    sc!(257, "openat", 4),
    sc!(258, "mkdirat", 3),
    sc!(259, "mknodat", 4),
    sc!(260, "fchownat", 5),
    sc!(261, "futimesat", 3),
    sc!(262, "newfstatat", 4),
    sc!(263, "unlinkat", 3),
    sc!(264, "renameat", 4),
    sc!(265, "linkat", 5),
    sc!(266, "symlinkat", 3),
    sc!(267, "readlinkat", 4),
    sc!(268, "fchmodat", 3),
    sc!(269, "faccessat", 3),
    sc!(270, "pselect6", 6),
    sc!(271, "ppoll", 5),
    sc!(272, "unshare", 1),
    sc!(273, "set_robust_list", 2),
    sc!(274, "get_robust_list", 3),
    sc!(275, "splice", 6),
    sc!(276, "tee", 4),
    sc!(277, "sync_file_range", 4),
    sc!(278, "vmsplice", 4),
    sc!(279, "move_pages", 6),
    sc!(280, "utimensat", 4),
    sc!(281, "epoll_pwait", 6),
    sc!(282, "signalfd", 3),
    sc!(283, "timerfd_create", 2),
    sc!(284, "eventfd", 1),
    sc!(285, "fallocate", 4),
    sc!(286, "timerfd_settime", 4),
    sc!(287, "timerfd_gettime", 2),
    sc!(288, "accept4", 4),
    sc!(289, "signalfd4", 4),
    sc!(290, "eventfd2", 2),
    sc!(291, "epoll_create1", 1),
    sc!(292, "dup3", 3),
    sc!(293, "pipe2", 2),
    sc!(294, "inotify_init1", 1),
    sc!(295, "preadv", 4),
    sc!(296, "pwritev", 4),
    sc!(297, "rt_tgsigqueueinfo", 4),
    sc!(298, "perf_event_open", 5),
    sc!(299, "recvmmsg", 5),
    sc!(300, "fanotify_init", 2),
    sc!(301, "fanotify_mark", 5),
    sc!(302, "prlimit64", 4),
    sc!(303, "name_to_handle_at", 5),
    sc!(304, "open_by_handle_at", 3),
    sc!(305, "clock_adjtime", 2),
    sc!(306, "syncfs", 1),
    sc!(307, "sendmmsg", 4),
    sc!(308, "setns", 2),
    sc!(309, "getcpu", 3),
    sc!(310, "process_vm_readv", 6),
    sc!(311, "process_vm_writev", 6),
    sc!(312, "kcmp", 5),
    sc!(313, "finit_module", 3),
    sc!(314, "sched_setattr", 3),
    sc!(315, "sched_getattr", 4),
    sc!(316, "renameat2", 5),
    sc!(317, "seccomp", 3),
    sc!(318, "getrandom", 3),
    sc!(319, "memfd_create", 2),
    sc!(320, "kexec_file_load", 5),
    sc!(321, "bpf", 3),
    sc!(322, "execveat", 5),
    sc!(323, "userfaultfd", 1),
    sc!(324, "membarrier", 3),
    sc!(325, "mlock2", 2),
    sc!(326, "copy_file_range", 6),
    sc!(327, "preadv2", 5),
    sc!(328, "pwritev2", 5),
    sc!(329, "pkey_mprotect", 4),
    sc!(330, "pkey_alloc", 2),
    sc!(331, "pkey_free", 1),
    sc!(332, "statx", 5),
    sc!(333, "io_pgetevents", 6),
    sc!(334, "rseq", 4),
    sc!(335, "uretprobe", 0),
    sc!(336, "uprobe", 0),
    sc!(424, "pidfd_send_signal", 4),
    sc!(425, "io_uring_setup", 2),
    sc!(426, "io_uring_enter", 6),
    sc!(427, "io_uring_register", 4),
    sc!(428, "open_tree", 3),
    sc!(429, "move_mount", 5),
    sc!(430, "fsopen", 2),
    sc!(431, "fsconfig", 4),
    sc!(432, "fsmount", 3),
    sc!(433, "fspick", 3),
    sc!(434, "pidfd_open", 2),
    sc!(435, "clone3", 2),
    sc!(436, "close_range", 3),
    sc!(437, "openat2", 4),
    sc!(438, "pidfd_getfd", 3),
    sc!(439, "faccessat2", 4),
    sc!(440, "process_madvise", 5),
    sc!(441, "epoll_pwait2", 5),
    sc!(442, "mount_setattr", 5),
    sc!(443, "quotactl_fd", 4),
    sc!(444, "landlock_create_ruleset", 3),
    sc!(445, "landlock_add_rule", 3),
    sc!(446, "landlock_restrict_self", 2),
    sc!(447, "memfd_secret", 1),
    sc!(448, "process_mrelease", 2),
    sc!(449, "futex_waitv", 5),
    sc!(450, "set_mempolicy_home_node", 4),
    sc!(451, "cachestat", 3),
    sc!(452, "fchmodat2", 4),
    sc!(453, "map_shadow_stack", 3),
    sc!(454, "futex_wake", 4),
    sc!(455, "futex_wait", 6),
    sc!(456, "futex_requeue", 4),
    sc!(457, "statmount", 4),
    sc!(458, "listmount", 4),
    sc!(459, "lsm_get_self_attr", 4),
    sc!(460, "lsm_set_self_attr", 4),
    sc!(461, "lsm_list_modules", 3),
    sc!(462, "mseal", 3),
    sc!(463, "setxattrat", 6),
    sc!(464, "getxattrat", 6),
    sc!(465, "listxattrat", 5),
    sc!(466, "removexattrat", 4),
    sc!(467, "open_tree_attr", 5),
    sc!(468, "file_getattr", 5),
    sc!(469, "file_setattr", 5),
    sc!(470, "listns", 4),
    sc!(471, "rseq_slice_yield", 0),
    sc!(472, "fchroot", 2),
];

/// Binary search by number.  The table is sorted; invalid numbers yield
/// `None` so the dispatcher can produce `-ENOSYS`.
pub fn lookup(nr: u64) -> Option<&'static SyscallInfo> {
    if nr > u16::MAX as u64 {
        return None;
    }
    let nr = nr as u16;
    let mut lo = 0usize;
    let mut hi = SYSCALLS.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        let row = &SYSCALLS[mid];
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

pub fn name(nr: u64) -> Option<&'static str> {
    lookup(nr).map(|s| s.name)
}

pub fn nargs(nr: u64) -> Option<u8> {
    lookup(nr).map(|s| s.nargs)
}

// ---------------------------------------------------------------------------
// Constants used by the dispatcher and by the kernel stubs.
// Only the calls that have a concrete FerrumOS implementation plan are named
// here; the table above remains the source of truth for everything else.
// ---------------------------------------------------------------------------

pub mod nr {
    pub const READ: u64 = 0;
    pub const WRITE: u64 = 1;
    pub const OPEN: u64 = 2;
    pub const CLOSE: u64 = 3;
    pub const STAT: u64 = 4;
    pub const FSTAT: u64 = 5;
    pub const LSTAT: u64 = 6;
    pub const POLL: u64 = 7;
    pub const LSEEK: u64 = 8;
    pub const MMAP: u64 = 9;
    pub const MPROTECT: u64 = 10;
    pub const MUNMAP: u64 = 11;
    pub const BRK: u64 = 12;
    pub const RT_SIGACTION: u64 = 13;
    pub const RT_SIGPROCMASK: u64 = 14;
    pub const RT_SIGRETURN: u64 = 15;
    pub const IOCTL: u64 = 16;
    pub const PREAD64: u64 = 17;
    pub const PWRITE64: u64 = 18;
    pub const ACCESS: u64 = 21;
    pub const SCHED_YIELD: u64 = 24;
    pub const MREMAP: u64 = 25;
    pub const MADVISE: u64 = 28;
    pub const DUP: u64 = 32;
    pub const DUP2: u64 = 33;
    pub const NANOSLEEP: u64 = 35;
    pub const GETPID: u64 = 39;
    pub const SOCKET: u64 = 41;
    pub const CONNECT: u64 = 42;
    pub const ACCEPT: u64 = 43;
    pub const SENDTO: u64 = 44;
    pub const RECVFROM: u64 = 45;
    pub const SENDMSG: u64 = 46;
    pub const RECVMSG: u64 = 47;
    pub const SHUTDOWN: u64 = 48;
    pub const BIND: u64 = 49;
    pub const LISTEN: u64 = 50;
    pub const GETSOCKNAME: u64 = 51;
    pub const GETPEERNAME: u64 = 52;
    pub const SOCKETPAIR: u64 = 53;
    pub const SETSOCKOPT: u64 = 54;
    pub const GETSOCKOPT: u64 = 55;
    pub const CLONE: u64 = 56;
    pub const FORK: u64 = 57;
    pub const VFORK: u64 = 58;
    pub const EXECVE: u64 = 59;
    pub const EXIT: u64 = 60;
    pub const WAIT4: u64 = 61;
    pub const KILL: u64 = 62;
    pub const UNAME: u64 = 63;
    pub const FCNTL: u64 = 72;
    pub const GETCWD: u64 = 79;
    pub const CHDIR: u64 = 80;
    pub const RENAME: u64 = 82;
    pub const MKDIR: u64 = 83;
    pub const RMDIR: u64 = 84;
    pub const UNLINK: u64 = 87;
    pub const READLINK: u64 = 89;
    pub const UMASK: u64 = 95;
    pub const GETTIMEOFDAY: u64 = 96;
    pub const GETRLIMIT: u64 = 97;
    pub const SYSINFO: u64 = 99;
    pub const GETUID: u64 = 102;
    pub const GETGID: u64 = 104;
    pub const GETEUID: u64 = 107;
    pub const GETEGID: u64 = 108;
    pub const GETPPID: u64 = 110;
    pub const GETTID: u64 = 186;
    pub const SIGALTSTACK: u64 = 131;
    pub const SETSID: u64 = 112;
    pub const PRCTL: u64 = 157;
    pub const ARCH_PRCTL: u64 = 158;
    pub const SETRLIMIT: u64 = 160;
    pub const SCHED_SETPARAM: u64 = 142;
    pub const SCHED_GETPARAM: u64 = 143;
    pub const SCHED_SETSCHEDULER: u64 = 144;
    pub const SCHED_GETSCHEDULER: u64 = 145;
    pub const FUTEX: u64 = 202;
    pub const SCHED_SETAFFINITY: u64 = 203;
    pub const SCHED_GETAFFINITY: u64 = 204;
    pub const SET_THREAD_AREA: u64 = 205;
    pub const GET_THREAD_AREA: u64 = 211;
    pub const EPOLL_CREATE: u64 = 213;
    pub const GETDENTS64: u64 = 217;
    pub const SET_TID_ADDRESS: u64 = 218;
    pub const RESTART_SYSCALL: u64 = 219;
    pub const CLOCK_GETTIME: u64 = 228;
    pub const CLOCK_GETRES: u64 = 229;
    pub const CLOCK_NANOSLEEP: u64 = 230;
    pub const EXIT_GROUP: u64 = 231;
    pub const EPOLL_WAIT: u64 = 232;
    pub const EPOLL_CTL: u64 = 233;
    pub const TGKILL: u64 = 234;
    pub const OPENAT: u64 = 257;
    pub const NEWFSTATAT: u64 = 262;
    pub const UNLINKAT: u64 = 263;
    pub const RENAMEAT: u64 = 264;
    pub const READLINKAT: u64 = 267;
    pub const FCHMODAT: u64 = 268;
    pub const PSELECT6: u64 = 270;
    pub const PPOLL: u64 = 271;
    pub const SET_ROBUST_LIST: u64 = 273;
    pub const GET_ROBUST_LIST: u64 = 274;
    pub const UTIMENSAT: u64 = 280;
    pub const EPOLL_PWAIT: u64 = 281;
    pub const TIMERFD_CREATE: u64 = 283;
    pub const EVENTFD: u64 = 284;
    pub const FALLOCATE: u64 = 285;
    pub const ACCEPT4: u64 = 288;
    pub const EVENTFD2: u64 = 290;
    pub const EPOLL_CREATE1: u64 = 291;
    pub const DUP3: u64 = 292;
    pub const PIPE2: u64 = 293;
    pub const INOTIFY_INIT1: u64 = 294;
    pub const PRLIMIT64: u64 = 302;
    pub const GETRANDOM: u64 = 318;
    pub const MEMFD_CREATE: u64 = 319;
    pub const EXECVEAT: u64 = 322;
    pub const RSEQ: u64 = 334;
    pub const CLONE3: u64 = 435;
    pub const CLOSE_RANGE: u64 = 436;
    pub const OPENAT2: u64 = 437;
    pub const FACCESSAT2: u64 = 439;
    pub const EPOLL_PWAIT2: u64 = 441;
    pub const FCHMODAT2: u64 = 452;
}
