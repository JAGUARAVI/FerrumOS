//! System call dispatch (int 0x80). See docs/SYSCALL_ABI.md.

use crate::console;
use crate::idt::TrapFrame;
use crate::sched;
use crate::user;
use crate::vfs;
use core::mem::MaybeUninit;

const SYS_EXIT: u64 = 0;
const SYS_WRITE: u64 = 1;
const SYS_READ: u64 = 2;
const SYS_GETPID: u64 = 3;
const SYS_YIELD: u64 = 4;
const SYS_SLEEP: u64 = 5;
const SYS_UPTIME: u64 = 6;
const SYS_BRK: u64 = 7;
const SYS_OPEN: u64 = 8;
const SYS_CLOSE: u64 = 9;
const SYS_TICKS: u64 = 10;
const SYS_GETPPID: u64 = 11;
const SYS_UNAME: u64 = 12;
const SYS_KILL: u64 = 13;
const SYS_WAIT: u64 = 14;
const SYS_SPAWN: u64 = 15;
const SYS_READDIR: u64 = 16;
const SYS_STAT: u64 = 17;
const SYS_TIME: u64 = 18;
const SYS_INFO: u64 = 19;
const SYS_FB_INFO: u64 = 20;
const SYS_FB_MAP: u64 = 21;
const SYS_INPUT: u64 = 22;
const SYS_MMAP: u64 = 23;
const SYS_MUNMAP: u64 = 24;
const SYS_PIPE: u64 = 25;
const SYS_RANDOM: u64 = 26;
const SYS_GUI: u64 = 27;
const SYS_PS: u64 = 28;
const SYS_MKDIR: u64 = 29;
const SYS_UNLINK: u64 = 30;
const SYS_WRITE_FILE: u64 = 31;
const SYS_SHUTDOWN: u64 = 32;
const SYS_SOCKET: u64 = 33;
const SYS_CONNECT: u64 = 34;
const SYS_SEND: u64 = 35;
const SYS_RECV: u64 = 36;
const SYS_RESOLVE: u64 = 37;
const SYS_NETINFO: u64 = 38;
const SYS_MOUNT: u64 = 39;
const SYS_UMOUNT: u64 = 40;
const SYS_MOUNTS: u64 = 41;
const SYS_RENAME: u64 = 42;
const SYS_CLIPBOARD_SET: u64 = 43;
const SYS_CLIPBOARD_GET: u64 = 44;
const SYS_LSEEK: u64 = 45;
const SYS_FSTAT: u64 = 46;
const SYS_FTRUNCATE: u64 = 47;
const SYS_RMDIR: u64 = 48;
const SYS_CHMOD: u64 = 49;
const SYS_CHOWN: u64 = 50;
const SYS_LINK: u64 = 51;
const SYS_SYMLINK: u64 = 52;
const SYS_READLINK: u64 = 53;
/// Native `dup2` (shell ABI).
const SYS_DUP2: u64 = 54;
/// Native spawn with argv/envp/stdio (shell ABI).
const SYS_SPAWN_EX: u64 = 55;
/// Native in-place exec with argv/envp (`docs/SYSCALL_ABI.md`).
const SYS_EXEC: u64 = 56;
/// Native parent -> Linux x86_64 child bridge.
const SYS_SPAWN_LINUX: u64 = 57;
// Terminal / job-control surface (native `int 0x80` / `syscall` table).
// 54..=57 are the shell ABI, 58..=67 are the terminal block.  66 is retired
// (it briefly held a duplicate dup2) and is not dispatched.
const SYS_IOCTL: u64 = 58;
const SYS_SETSID: u64 = 59;
const SYS_GETPGRP: u64 = 60;
const SYS_GETSID: u64 = 61;
const SYS_SIGACTION: u64 = 62;
const SYS_SIGRETURN: u64 = 63;
const SYS_SIGPROCMASK: u64 = 64;
const SYS_WAIT_STATUS: u64 = 65;
const SYS_SETPGID: u64 = 67;

// Native IPC/device block.  `SYS_IOCTL` (58) is shared with the terminal
// block above; 68..=76 are the AF_UNIX/memfd/device additions.
/// `socketpair(AF_UNIX, type, proto, fds)` (`docs/USERLAND.md`).
const SYS_SOCKETPAIR: u64 = 68;
/// `bind(fd, sockaddr_un, len)`.
const SYS_BIND: u64 = 69;
/// `listen(fd, backlog)`.
const SYS_LISTEN: u64 = 70;
/// `accept(fd, sockaddr_un, lenptr)`; blocks for at most 60 s.
const SYS_ACCEPT: u64 = 71;
/// `sendmsg(fd, msghdr, flags)` with `SCM_RIGHTS`.
const SYS_SENDMSG: u64 = 72;
/// `recvmsg(fd, msghdr, flags)` with `SCM_RIGHTS`.
const SYS_RECVMSG: u64 = 73;
/// `memfd_create(name, name_len, flags)`.
const SYS_MEMFD_CREATE: u64 = 74;
/// `mmap_fd(fd, len, prot, flags, offset)` (shared memfd/file/DRM pages).
const SYS_MMAP_FD: u64 = 75;
/// `poll(pollfd*, nfds, timeout_ms)`.
const SYS_POLL: u64 = 76;
// Native ABI M1 additions (keep the Linux ABI table untouched).
/// `clock_gettime(clockid, timespec*)`; clockid 0 = realtime, 1 = monotonic.
const SYS_CLOCK_GETTIME: u64 = 77;
/// `readv(fd, iovec*, count)`; up to `NATIVE_IOV_MAX` iovecs of 16 bytes each.
const SYS_READV: u64 = 78;
/// `writev(fd, iovec*, count)`; up to `NATIVE_IOV_MAX` iovecs of 16 bytes each.
const SYS_WRITEV: u64 = 79;
/// Maximum iovec count for `readv`/`writev`, matching Linux `IOV_MAX`.
///
/// This was 8, which real callers exceed: a writev-based client assembles one
/// header per segment (HTTP/2 and TLS records especially), and glibc's stdio
/// can emit more than eight.  Linux allows `IOV_MAX = 1024`; anything smaller
/// makes a portable program fail with `EINVAL` for a count Linux accepts.  The
/// array is walked `IOV_BATCH` entries at a time, so the stack cost does not
/// scale with this number.
const NATIVE_IOV_MAX: usize = 1024;
/// Iovecs handled per batch.  This is deliberately 8, the old fixed limit:
/// one batch costs exactly the 128-byte raw plus 128-byte decoded stack arrays
/// the pre-widening code used, so the common `count <= 8` call is byte-for-byte
/// the same work as before.  A larger batch (32 was tried) zero-initialises
/// 1 KiB on every writev and measurably regressed the memfd benchmark from
/// 1.49x to 1.04x against the repeated-write path.
const IOV_BATCH: usize = 8;

// Native ABI M2: registered poll sets.  Additive native-table entries; the
// Linux `poll`/`ppoll` path is untouched.
/// `pollset_register(pollfd*, count, flags)`.
const SYS_POLLSET_REGISTER: u64 = 80;
/// `pollset_wait(handle, u16 *revents, count, timeout_ms)`.
const SYS_POLLSET_WAIT: u64 = 81;
/// `pollset_free(handle)`.
const SYS_POLLSET_FREE: u64 = 82;
/// Native credential/authority block (users/permissions M1a).  Numbers
/// 83-97 belong to the native fork/thread/memory slice, so auth lives at
/// 98-101; the Linux table is untouched.
/// 98 = `cred` (GET/SET/DERIVE/REVOKE/LIST), 99 = `session` (JOIN/LEAVE/GET),
/// 100 = `audit` (APPEND/READ), 101 = `peercred`.
const SYS_CRED: u64 = 98;
const SYS_SESSION: u64 = 99;
const SYS_AUDIT: u64 = 100;
const SYS_PEERCRED: u64 = 101;
/// Network-control block (NET-M1b).  `102` = `netctl` (GET/DHCP/SET static),
/// `103` = `hostname` (GET/SET UTS nodename); `104` stays reserved.
const SYS_NETCTL: u64 = 102;
const SYS_HOSTNAME: u64 = 103;
/// Extended native metadata.  `104` stays reserved for networking.
const SYS_STAT_META: u64 = 105;
/// Per-task working directory (native ABI, not the Linux table).
/// `106` = `chdir(path, len)`; `107` = `getcwd(buf, len)`.  Native paths were
/// absolute-only until these existed, so every tool had to re-join a logical
/// `PWD` string; the kernel now owns the cwd and `vfs::resolve_walk` accepts
/// relative paths.  `109` is the kernel-mediated ping probe and `110` is the
/// native grouped-commit filesystem transaction; 111-127 remain reserved.
const SYS_CHDIR: u64 = 106;
const SYS_GETCWD: u64 = 107;
/// `mmap_info(MmapArenaInfo*)` -> 0: native anonymous-arena occupancy in
/// 4 KiB granules for the calling address space.  Debug/observability only;
/// this is the counter that makes a one-way arena visible.
const SYS_MMAP_INFO: u64 = 108;
/// `ping(PingReq*, PingResp*)` -> 0 or a negative errno: one kernel-mediated
/// ICMP/ICMPv6 echo probe.  Deliberately unprivileged — it is a bounded
/// reachability probe over the stack's own echo client, not a raw ICMP
/// socket, so it grants no packet-crafting or spoofing primitive (the reply
/// is one datagram to the address the caller named, and the kernel owns
/// every header byte).  See docs/SYSCALL_ABI.md.
const SYS_PING: u64 = 109;
/// Grouped-commit filesystem transaction: `op` 0 = begin, 1 = end/publish.
/// Native-only.  Used by `pkg` to turn a package install into one durable
/// FerrumFS2 superblock publication instead of one per file operation.
const SYS_FS_TXN: u64 = 110;

// Native ABI M3: bounded batched completion ring.  Additive native-table
// entries; the Linux io_uring table is separate and untouched.
/// `ring_submit(fd, op, buf, len, arg)` -> 0 (queued) or a negative errno.
/// Queues one operation against an existing descriptor; the description is
/// pinned immediately, so a `close` after submission does not invalidate it.
/// 111 = submit, 112 = wait (drain completions).  See docs/SYSCALL_ABI.md.
const SYS_RING_SUBMIT: u64 = 111;
/// `ring_wait(min_complete, timeout_ms)` -> number of completions written.
/// Completions are drained into the caller's per-task ring buffer, which
/// `ring_completions` points at.  Bounded: `NATIVE_RING_DEPTH` slots.
const SYS_RING_WAIT: u64 = 112;
/// `ring_completions(NativeCompl *out, max)` -> count copied; 0 when empty.
const SYS_RING_COMPLETIONS: u64 = 113;
/// `dup(fd)` -> the lowest free descriptor sharing the open-file
/// description.  The native ABI only had `dup2`; `dup` is the common
/// refcount path and its absence forced callers into a scan of their own.
const SYS_DUP: u64 = 114;

const CRED_GET: u64 = 0;
const CRED_SET: u64 = 1;
const CRED_DERIVE: u64 = 2;
const CRED_REVOKE: u64 = 3;
const CRED_LIST: u64 = 4;

const SESSION_JOIN: u64 = 0;
const SESSION_LEAVE: u64 = 1;
const SESSION_GET: u64 = 2;

const AUDIT_APPEND: u64 = 0;
const AUDIT_READ: u64 = 1;

// Native process/thread block (ABI v2 addendum).  Additive native-table
// entries only: the Linux syscall table is a separate dispatcher and is never
// reachable from these numbers.
/// `fork()`: returns the child pid in the parent, 0 in the child.
const SYS_FORK: u64 = 83;
/// `thread_create(entry, arg, stack_top, tls_base)` -> tid.
const SYS_THREAD_CREATE: u64 = 84;
/// `thread_join(tid, i32 *status)` -> 0.
const SYS_THREAD_JOIN: u64 = 85;
/// `thread_detach(tid)` -> 0.
const SYS_THREAD_DETACH: u64 = 86;
/// `gettid()` -> unique thread id (== pid for a single-threaded process).
const SYS_GETTID: u64 = 87;
/// `set_tls(base)`: install the caller's IA32_FS_BASE immediately.
const SYS_SET_TLS: u64 = 88;
/// `get_tls()` -> the caller's IA32_FS_BASE.
const SYS_GET_TLS: u64 = 89;
/// `mmap_lazy(len, prot)`: same result as `SYS_MMAP` but frames are allocated
/// on first touch (thread stacks).  Native-only.
const SYS_MMAP_LAZY: u64 = 90;
/// `thread_exit(code)`: exit only the calling worker thread.
const SYS_THREAD_EXIT: u64 = 91;
/// `futex(addr, op, val, timeout_ms, addr2, nr)`.
const SYS_FUTEX: u64 = 92;
/// `mprotect(addr, len, prot)`; M1 implements PROT_NONE on demand-zero pages
/// (thread-stack guard pages) and returns ENOTSUP for other transitions.
const SYS_MPROTECT: u64 = 94;
/// `thread_join_timeout(tid, i32 *status, timeout_ms)`.
const SYS_THREAD_JOIN_TIMEOUT: u64 = 97;
/// One registered set holds at most 64 descriptors (8 bytes of input each).
const NATIVE_POLLSET_FDS: usize = 64;
/// Per-address-space registered sets.  Small on purpose: a process that needs
/// more can keep several sets or use `SYS_POLL`.
const NATIVE_POLLSET_SETS: usize = 4;
/// `SYS_READDIR` fills at most this many entries per call.
///
/// The old window was 32 entries, which is smaller than a stock `/bin` (the
/// initrd ships ~90 programs), so every directory lister silently saw a
/// prefix.  The native `readdir` call has no directory-offset cookie, so the
/// window *is* the whole namespace a caller can observe in one pass; it is
/// therefore sized for the tree, not for the stack: the kernel serializes
/// entries into a small fixed batch and copies each batch out, so the frame
/// cost does not grow with the window.  A v2 entry is 272 bytes, so a
/// 4096-entry window is 1.06 MiB of *caller* memory; the kernel's own batch
/// is 8 entries (2,176 bytes) and lives in `sys_readdir`'s frame.
const NATIVE_READDIR_MAX: usize = 4096;

/// Native `read`, `write`, `readv` and `writev` accept at most this many
/// bytes per call (the old cap was 1 MiB).  Every backend already loops in
/// bounded inner chunks, so this is a length-validation bound, not a buffer
/// allocation: it exists so a bogus/hostile length fails fast.  16 MiB is
/// 8x the largest single page-cache object a native program can map and well
/// below the 64 MiB user window, so no legal buffer can exceed it.
const NATIVE_IO_MAX: usize = 16 * 1024 * 1024;

/// Hard ceiling on one native `poll` descriptor array.  The old value was
/// 1024, which a server-style program with a full descriptor table reaches;
/// entries are copied in 64-descriptor batches, so the frame is constant.
/// It stays below `fdtable::FD_HARD_MAX` (65536) on purpose: a poll that
/// large is a throughput problem, not a correctness one, and 8192 is 8x the
/// old bound while keeping one blocking iteration's work bounded.
const NATIVE_POLL_MAX: usize = 8192;

/// [`SYS_WRITE_FILE`] whole-file helper bound.  The old 4 KiB cap was smaller
/// than one editor buffer page; 64 KiB matches `FILE_WRITE_CHUNK`, the size
/// the descriptor write path already materialises in one VFS transaction.
const NATIVE_WRITE_FILE_MAX: usize = FILE_WRITE_CHUNK;

const EINVAL: i64 = -1;
const ENOMEM: i64 = -2;
const ENOENT: i64 = -3;
const EBADF: i64 = -4;
const EFAULT: i64 = -5;
const EAGAIN: i64 = -6;
const EINTR: i64 = -7;
const ENOSYS: i64 = -8;
const ETIMEDOUT: i64 = -10;
const ESRCH: i64 = -11;
const EDEADLK: i64 = -12;
const ENOTSUP: i64 = -14;
const ENODEV: i64 = -19;
const EACCES: i64 = -13;
const ENOTDIR: i64 = -20;
const EISDIR: i64 = -21;
/// Name longer than `vfs::NAME_MAX - 1` (255 usable bytes); Linux `ENAMETOOLONG`.
const ENAMETOOLONG: i64 = -36;
/// Buffer too small (`SYS_GETCWD`); matches the Linux ERANGE value.
const ERANGE: i64 = -34;
const ENOTTY: i64 = -25;
const ESPIPE: i64 = -29;
const ELOOP: i64 = -40;
/// `SYS_NETCTL` DHCP while the carrier is down.  The native errno space is
/// compact; this appends a networking code without reusing filesystem ones.
const ENETDOWN: i64 = -41;
/// The native table has no `ENOTSOCK`; a non-socket descriptor gets `EINVAL`.
const ENOTSOCK_NATIVE: i64 = EINVAL;

// `SYS_IOCTL` and the PTY data path return the Linux errno values for the
// terminal subset (EIO -5, ENXIO -6, ENOTTY -25, EPERM -1), matching the
// PTY/termios core in kernel/src/pty.rs.  `EIO` and `EFAULT` therefore share
// the value -5 in the native table; see docs/SHELL.md.
const EIO_NATIVE: i64 = -5;
const ENXIO: i64 = -6;

const WNOHANG: u32 = 1;
const WUNTRACED: u32 = 2;
const WCONTINUED: u32 = 8;

const SIG_DFL: u64 = 0;
const SIG_IGN: u64 = 1;

/// Trap frame shared by the native `syscall` entry and the legacy `int 0x80`
/// gate.  Field order is load-bearing: `linux::LinuxRegs` is the first 16
/// fields, and both assembly entries write this exact layout (144 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NativeRegs {
    pub rax: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub r10: u64,
    pub r8: u64,
    pub r9: u64,
    pub user_rsp: u64,
    pub user_rip: u64,
    pub rflags: u64,
    pub rbx: u64,
    pub rbp: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    /// Only meaningful for the `int 0x80` entry, where the native ABI
    /// preserves every register.  `syscall` clobbers rcx/r11 architecturally.
    pub rcx: u64,
    pub r11: u64,
}

const NATIVE_FRAME_BYTES: usize = core::mem::size_of::<NativeRegs>();
const _: () = assert!(NATIVE_FRAME_BYTES == 144);

// Native open flags use the Linux numeric values so userland and the Linux
// ABI describe the same intent.  The fd table stores its own compact
// O_ACCMODE/O_APPEND subset.
const O_RDONLY: usize = 0;
const O_WRONLY: usize = 0o1;
const O_RDWR: usize = 0o2;
const O_ACCMODE: usize = 0o3;
const O_CREAT: usize = 0x40;
const O_EXCL: usize = 0x80;
const O_NOCTTY: usize = 0x100;
const O_TRUNC: usize = 0x200;
const O_APPEND: usize = 0x400;
const O_NONBLOCK: usize = 0x800;
/// Native `O_DIRECT`: bypass the page cache for a bounded streaming read.
const O_DIRECT: usize = 0x4000;
const O_DIRECTORY: usize = 0x10000;
const O_NOFOLLOW: usize = 0x20000;
/// Native `O_NO_SYMLINKS`: reject every symbolic-link path component,
/// including the final one, in one atomic resolution.  Stronger than the
/// `O_NOFOLLOW` final-component check and used by package verification.
const O_NO_SYMLINKS: usize = 0x200000;
const O_CLOEXEC: usize = 0x80000;
const O_VALID: usize = O_ACCMODE
    | O_CREAT
    | O_EXCL
    | O_NOCTTY
    | O_TRUNC
    | O_APPEND
    | O_NONBLOCK
    | O_DIRECT
    | O_DIRECTORY
    | O_NOFOLLOW
    | O_NO_SYMLINKS
    | O_CLOEXEC;

const SEEK_SET: usize = 0;
const SEEK_CUR: usize = 1;
const SEEK_END: usize = 2;

fn fd_err(err: sched::fdtable::FdError) -> i64 {
    use sched::fdtable::FdError;
    match err {
        FdError::BadF => EBADF,
        FdError::MFile | FdError::NoMem => ENOMEM,
        FdError::Inval => EINVAL,
    }
}

#[repr(C)]
pub struct FbInfo {
    pub addr: u64,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub bpp: u32,
    pub red_mask: u32,
    pub green_mask: u32,
    pub blue_mask: u32,
    pub present: u32,
    pub _pad: u64,
}

#[repr(C)]
pub struct SysInfo {
    pub uptime_ms: u64,
    pub total_mem: u64,
    pub free_mem: u64,
    pub used_mem: u64,
    pub tsc_hz: u64,
    pub cpu_count: u32,
    pub tasks: u32,
    pub fb_width: u32,
    pub fb_height: u32,
    pub fb_pitch: u32,
    pub fb_bpp: u32,
    pub gui: u32,
    pub _pad: u32,
}

/// One `SYS_READDIR` entry.
///
/// The native layout history is:
///
/// ```text
///   v0  char name[64]; u8 kind; u8 _pad[7]; u64 size;          // 80 bytes
///   v1  char name[64]; u8 kind; u8 version; u8 _pad[2];
///       u32 node; u64 size;                                    // 80 bytes
///   v2  char name[256]; u8 kind; u8 version; u8 _pad[2];
///       u32 node; u64 size;                                    // 272 bytes
/// ```
///
/// v0 and v1 are the same size: the v1 node-id widen reused the seven `_pad`
/// bytes the kernel always wrote as zero, so a v0 consumer kept working and a
/// v1 consumer could tell the kernels apart (`version == 0` from a v0 kernel).
///
/// v2 is the **name-width fix**.  The VFS and FerrumFS2 both store 255-byte
/// names, but v0/v1 carried 63 usable bytes, so a host-created longer name was
/// listed as a truncated prefix that could not be opened.  v2 carries the full
/// 255-byte name plus a NUL, so the record grows to 272 bytes and the stride
/// changes.  Because the stride is part of the wire contract, a caller selects
/// the layout explicitly: `SYS_READDIR`'s `max` argument ORs in
/// [`READDIR_V2`].  A caller that does not set the flag gets v1 records and
/// never sees a v2 record; if the directory contains a name longer than 63
/// bytes that call fails with `ENAMETOOLONG` rather than truncating it.  A
/// v2 caller that forgets the flag therefore cannot mis-parse a v2 kernel: it
/// gets v1 records whose `version` is 1 (or a loud `ENAMETOOLONG`).
/// See docs/SYSCALL_ABI.md.
#[repr(C)]
pub struct Dirent {
    /// NUL-terminated directory-entry name; up to 255 usable bytes.
    pub name: [u8; 256],
    /// 1 = directory, 0 = anything else.  This is the legacy two-valued
    /// field; use `SYS_STAT_META`'s `kind` for the full file/directory/
    /// symlink/other split.
    pub kind: u8,
    /// [`DIRENT_VERSION`] (`2`) at this stride; a legacy-stride call writes
    /// [`DIRENT_V1_VERSION`] (`1`) into the `DirentV1` record instead.
    pub version: u8,
    pub _pad: [u8; 2],
    /// VFS node index of this entry, widened from the 16-bit node cache to
    /// `u32` so it is lossless up to `vfs::MAX_NODES` (2^18).  Stable while
    /// the entry stays live and never zero for a listed entry.  This is the
    /// in-memory node id, not the persistent filesystem inode: that one is
    /// `FsMeta.ino` (`u64`) from `SYS_STAT_META`.
    pub node: u32,
    pub size: u64,
}
/// `Dirent.version` written by this kernel at the v2 stride.  A reader that
/// observes 1 is talking to a 80-byte-stride kernel and must not read past
/// `name[64]`.
pub const DIRENT_VERSION: u8 = 2;
const _: () = assert!(core::mem::size_of::<Dirent>() == 272);

/// `SYS_READDIR` `max` flag: fill the caller's buffer with [`Dirent`] v2
/// records (272-byte stride) instead of the legacy 80-byte v1 records.
///
/// The count of entries is the low bits, so `max` is
/// `READDIR_V2 | entries`.  `1 << 31` is far above [`NATIVE_READDIR_MAX`] and
/// cannot be mistaken for an entry count.  A v1 caller passes a plain count.
pub const READDIR_V2: usize = 1 << 31;

/// Legacy 80-byte `SYS_READDIR` record, written only to a caller that did not
/// pass [`READDIR_V2`].  It is v1 exactly: `name[64]`, `kind`, `version`,
/// two pad bytes, `u32 node`, `u64 size`.  It exists so a pre-widen consumer
/// observes the same stride and field offsets it was built against; this
/// kernel's `version` is 1 there (not 2), which is how such a consumer knows
/// it is not seeing v2.
#[repr(C)]
pub struct DirentV1 {
    pub name: [u8; 64],
    pub kind: u8,
    pub version: u8,
    pub _pad: [u8; 2],
    pub node: u32,
    pub size: u64,
}
/// `DirentV1.version` written by this kernel.
pub const DIRENT_V1_VERSION: u8 = 1;
const _: () = assert!(core::mem::size_of::<DirentV1>() == 80);

#[repr(C)]
pub struct Stat {
    pub size: u64,
    pub kind: u32,
    pub _pad: u32,
}

#[repr(C)]
pub struct MountInfo {
    pub point: [u8; 64],
    pub source: [u8; 24],
    pub kind: u8,
    pub rw: u8,
    pub _pad: [u8; 2],
    pub refs: u32,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

/// One bounded string in an `ExecReq`/`SpawnLinuxReq` vector.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ExecString {
    pub ptr: u64,
    pub len: u64,
}

/// `SYS_EXEC` (56).  `argv_ptr`/`envp_ptr` point at arrays of `ExecString`;
/// `flags` must be zero.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ExecReq {
    pub path_ptr: u64,
    pub path_len: u64,
    pub argv_ptr: u64,
    pub argc: u64,
    pub envp_ptr: u64,
    pub envc: u64,
    pub flags: u32,
    /* trailing C padding */
}

/// `SYS_SPAWN_LINUX` (57).  Stdio fields are parent fd numbers; -1 leaves the
/// inherited descriptor untouched.  Explicit descriptors are installed in
/// the child as fd 0/1/2 before it can run.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SpawnLinuxReq {
    pub path_ptr: u64,
    pub path_len: u64,
    pub argv_ptr: u64,
    pub argc: u64,
    pub envp_ptr: u64,
    pub envc: u64,
    pub stdin_fd: i32,
    pub stdout_fd: i32,
    pub stderr_fd: i32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PsEntry {
    pub pid: u32,
    pub ppid: u32,
    pub cpu_ticks: u64,
    pub state: u8,
    pub user: u8,
    pub prio: u8,
    pub _pad: u8,
    pub name: [u8; 32],
    pub _pad2: [u8; 8],
}

impl PsEntry {
    const fn empty() -> Self {
        PsEntry {
            pid: 0,
            ppid: 0,
            cpu_ticks: 0,
            state: 0,
            user: 0,
            prio: 0,
            _pad: 0,
            name: [0; 32],
            _pad2: [0; 8],
        }
    }
}

pub fn dispatch(frame: &mut TrapFrame) {
    if !frame.is_user() {
        frame.rax = ENOSYS as u64;
        return;
    }
    unsafe {
        let t = sched::current();
        if t.is_null() || (*t).abi != 0 {
            frame.rax = ENOSYS as u64;
            return;
        }
    }
    let ret = unsafe {
        dispatch_raw(
            frame.rax,
            frame.rdi,
            frame.rsi,
            frame.rdx,
            frame.r10,
            frame.r8,
            0,
            core::ptr::null_mut(),
        )
    };
    frame.rax = ret as u64;
    sched::preempt_point();
}

/// Lean entry used by the dedicated native `syscall` / `int 0x80` paths.
/// `frame` is the 144-byte `NativeRegs` on this task's kernel stack.  On
/// return `rax` is the syscall result and the frame may have been rewritten by
/// signal delivery or `SYS_EXEC` (`SYS_SIGRETURN` restores the interrupted
/// context).
#[no_mangle]
pub unsafe extern "C" fn dispatch_native_frame(frame: *mut NativeRegs) -> i64 {
    if frame.is_null() {
        return ENOSYS;
    }
    // ABI gate for the shared syscall/sysret entry.
    {
        let t = sched::current();
        if t.is_null() || (*t).abi != 0 {
            return ENOSYS;
        }
    }
    let f = &mut *frame;
    let ret = if f.rax == SYS_SIGRETURN {
        crate::native_sig::sigreturn(f)
    } else if f.rax == SYS_FORK {
        // Fork needs the caller's full register image; it is handled here
        // rather than in `dispatch_raw`, which has no saved user frame.
        sys_fork(f)
    } else {
        dispatch_raw(f.rax, f.rdi, f.rsi, f.rdx, f.r10, f.r8, f.r9, frame)
    };
    f.rax = ret as u64;
    // A descriptor teardown may have queued a terminal hangup while it held
    // the scheduler lock; deliver that before user-visible signal handling.
    crate::linux::drain_pty_events();
    crate::native_sig::deliver(f);
    // No `preempt_point` here: the timer interrupt is the preemption source
    // for user tasks, and Linux syscalls already return without one.  Keeping
    // the paths identical makes the native/Linux comparison honest and saves
    // an atomic swap on every fast syscall.
    crate::kstack::sample_after_syscall();
    f.rax as i64
}

/// Shared native syscall body (docs/SYSCALL_ABI.md).  `e`/`f` cover the
/// `r8`/`r9` argument slots; no current native call uses more than four.
#[inline(always)]
unsafe fn dispatch_raw(
    nr: u64,
    a: u64,
    b: u64,
    c: u64,
    d: u64,
    e: u64,
    f9: u64,
    frame: *mut NativeRegs,
) -> i64 {
    {
        match nr {
            SYS_EXIT => {
                sched::task_exit(a as i32);
            }
            SYS_WRITE => sys_write(a as i32, b, c as usize),
            SYS_READ => sys_read(a as i32, b, c as usize),
            SYS_GETPID => {
                // Time/identity calls are the natural refresh points; a
                // hot read/write/poll path does not pay the check.  A task
                // that never calls one is covered by the ring-3 cap
                // fallback in userlib (one clock trap per window).
                user::vdso_tick();
                sched::current_tgid() as i64
            }
            SYS_YIELD => {
                sched::yield_now();
                0
            }
            SYS_SLEEP => {
                sched::sleep_ms(a);
                0
            }
            SYS_UPTIME => {
                user::vdso_tick();
                crate::pit::uptime_ms() as i64
            }
            SYS_BRK => sys_brk(a),
            // path in rdi, length in rsi (docs/SYSCALL_ABI.md).  A few old
            // native probes still issue the pre-fix order (0, path, length);
            // accept that form too when rdi is the null sentinel, so both the
            // current userlib and the legacy raw call reach the same VFS code.
            SYS_OPEN => sys_open_compat(a, b, c),
            SYS_CLOSE => sys_close(a as i32),
            SYS_TICKS => {
                user::vdso_tick();
                crate::pit::tsc() as i64
            }
            SYS_GETPPID => {
                user::vdso_tick();
                (*sched::current()).parent as i64
            }
            SYS_UNAME => sys_uname(a, b as usize),
            SYS_KILL => {
                // A native signal number (0..=64) selects POSIX kill
                // semantics; larger values keep the historical
                // `kill(pid, exit_code)` behaviour of ABI v1/v2.
                let pid = a as i32;
                let arg = b as i32;
                if (0..=64).contains(&arg) {
                    let sig = arg as u64;
                    if pid > 0 {
                        // A native parent's Linux child is not reachable from
                        // the native signal path; keep the historical
                        // `kill(pid, exit_code)` bridge used by linuxspawn.
                        let linux_target = match sched::task_mut(pid as u32) {
                            Some(t) => (*t).abi != 0,
                            None => false,
                        };
                        if linux_target {
                            if sched::kill(pid as u32, arg) {
                                0
                            } else {
                                ENOENT
                            }
                        } else {
                            // A native worker TID resolves to its process
                            // leader: native signals are process-directed.
                            let target = sched::resolve_native_pid(pid as u32);
                            crate::native_sig::queue(target, sig)
                        }
                    } else if pid == 0 {
                        let pg = sched::get_pgid(sched::current_tgid());
                        if crate::native_sig::queue_pgrp(pg, sig) > 0 {
                            0
                        } else {
                            ENOENT
                        }
                    } else {
                        if crate::native_sig::queue_pgrp((-pid) as u32, sig) > 0 {
                            0
                        } else {
                            ENOENT
                        }
                    }
                } else if sched::kill(a as u32, arg) {
                    0
                } else {
                    ENOENT
                }
            }
            SYS_WAIT => {
                let parent = sched::current_tgid();
                let code = sched::wait_pid(a as u32, parent);
                if code >= 0 {
                    sched::reap(a as u32);
                }
                code
            }
            // Fork is handled in `dispatch_native_frame`.
            SYS_FORK => EINVAL,
            SYS_THREAD_CREATE => sys_thread_create(a, b, c, d),
            SYS_THREAD_JOIN => sys_thread_join_inner(a as u32, b, u64::MAX),
            SYS_THREAD_JOIN_TIMEOUT => sys_thread_join_inner(a as u32, b, c as u64),
            SYS_THREAD_DETACH => sys_thread_detach(a as u32),
            SYS_THREAD_EXIT => {
                let t = sched::current();
                if t.is_null() || (*t).abi != 0 || (*t).thread == 0 {
                    EINVAL
                } else {
                    sched::thread_exit(a as i32)
                }
            }
            SYS_GETTID => sched::current_tid() as i64,
            SYS_SET_TLS => {
                sched::set_fs_base_current(a);
                0
            }
            SYS_GET_TLS => sched::fs_base_current() as i64,
            SYS_MMAP_LAZY => sys_mmap_lazy(a as usize, b as u32),
            SYS_FUTEX => sys_futex(a, b, c, d, e, f9),
            SYS_MPROTECT => sys_mprotect(a, b as usize, c as u32),
            SYS_WAIT_STATUS => sys_wait_status(a as i32, b as u32, c),
            SYS_IOCTL => sys_ioctl(a as i32, b as u32, c),
            SYS_SETSID => sys_setsid(),
            SYS_GETPGRP => sys_getpgrp(),
            SYS_GETSID => sys_getsid(a as i32),
            SYS_SETPGID => sys_setpgid(a as i32, b as i32),
            SYS_SOCKETPAIR => sys_socketpair(a, b, c, d),
            SYS_BIND => sys_bind(a as i32, b, c as usize),
            SYS_LISTEN => sys_listen(a as i32, b as u32),
            SYS_ACCEPT => sys_accept(a as i32, b, c),
            SYS_SENDMSG => sys_sendmsg(a as i32, b, c),
            SYS_RECVMSG => sys_recvmsg(a as i32, b, c),
            SYS_MEMFD_CREATE => sys_memfd_create(a, b as usize, c),
            SYS_MMAP_FD => sys_mmap_fd(a as i32, b as usize, c as u32, d as u32, e),
            SYS_POLL => sys_poll(a, b as usize, c as i64),
            SYS_CLOCK_GETTIME => sys_clock_gettime(a, b),
            SYS_RING_SUBMIT => sys_ring_submit(a as i32, b, c, d as usize, e),
            SYS_RING_WAIT => sys_ring_wait(a as usize, b as u32),
            SYS_RING_COMPLETIONS => sys_ring_completions(a, b as usize),
            SYS_READV => sys_readv(a as i32, b, c as usize),
            SYS_WRITEV => sys_writev(a as i32, b, c as usize),
            SYS_POLLSET_REGISTER => sys_pollset_register(a, b as usize, c),
            SYS_POLLSET_WAIT => sys_pollset_wait(a, b, c as usize, d as i64),
            SYS_POLLSET_FREE => sys_pollset_free(a),
            SYS_CRED => sys_cred(a, b, c, d, e),
            SYS_SESSION => sys_session(a, b, c, d, e),
            SYS_AUDIT => sys_audit(a, b, c, d, e),
            SYS_PEERCRED => sys_peercred(a as i32, b, c as usize),
            SYS_NETCTL => sys_netctl(a, b),
            SYS_HOSTNAME => sys_hostname(a, b),
            SYS_PING => sys_ping(a, b),
            SYS_FS_TXN => sys_fs_txn(a),
            SYS_SIGACTION => {
                let pml4 = (*sched::current()).pml4;
                crate::native_sig::sigaction(a, b, c, pml4)
            }
            SYS_SIGRETURN => {
                // The current frame is not available in `dispatch_raw`.
                // `dispatch_native_frame` handles sigreturn before calling
                // this body so it can rewrite the trap frame in place.
                ENOSYS
            }
            SYS_SIGPROCMASK => {
                let pml4 = (*sched::current()).pml4;
                crate::native_sig::sigprocmask(a, b, c, pml4)
            }
            SYS_SPAWN => sys_spawn(a, b as usize, c as i32),
            SYS_READDIR => sys_readdir(a, b as usize, c, d as usize),
            SYS_STAT => sys_stat(a, b as usize, c),
            SYS_STAT_META => sys_stat_meta(a, b as usize, c),
            SYS_CHDIR => sys_chdir(a, b as usize),
            SYS_GETCWD => sys_getcwd(a, b as usize),
            SYS_MMAP_INFO => sys_mmap_info(a),
            SYS_TIME => sys_time(a, b as usize),
            SYS_INFO => sys_info(a),
            SYS_FB_INFO => sys_fb_info(a),
            SYS_FB_MAP => sys_fb_map(),
            SYS_INPUT => sys_input(a, b as usize, c),
            SYS_MMAP => sys_mmap(a as usize, b as u32),
            SYS_MUNMAP => sys_munmap(a, b as usize),
            SYS_PIPE => sys_pipe(a),
            SYS_RANDOM => sys_random(a, b as usize),
            SYS_GUI => {
                if a != 0 && !sched::gui_active() {
                    // Drop serial bytes that were still queued while the shell
                    // launched the GUI program (the `run /bin/browser ...`
                    // command must not type itself into the browser URL bar).
                    crate::input::clear_chars();
                    crate::input::clear_events();
                }
                sched::set_gui(a != 0);
                // The GUI program draws into the same linear framebuffer the
                // text console uses.  Quiesce the console while *any* GUI
                // process owns the pixels; `gui_active()` is reference-counted
                // across the compositor and the desktop, so the desktop's exit
                // cannot hand the scanout back while the compositor is alive.
                // Serial/dmesg keep working, so the harness transcript is
                // unchanged.
                crate::console::set_fb_owned(sched::gui_active());
                0
            }
            SYS_PS => sys_ps(a, b as usize),
            SYS_MKDIR => sys_mkdir(a, b as usize),
            SYS_UNLINK => sys_unlink(a, b as usize),
            SYS_WRITE_FILE => sys_write_file(a, b as usize, c, d as usize),
            SYS_SOCKET => sys_socket(a, b, c),
            SYS_CONNECT => sys_connect(a as i32, b, c as usize),
            SYS_SEND => sys_send(a as i32, b, c as usize, d),
            SYS_RECV => sys_recv(a as i32, b, c as usize, d),
            SYS_RESOLVE => sys_resolve(a, b as usize, c),
            SYS_NETINFO => sys_netinfo(a),
            SYS_MOUNT => sys_mount(a, b as usize, c, d as usize, e),
            SYS_UMOUNT => sys_umount(a, b as usize),
            SYS_MOUNTS => sys_mounts(a, b as usize),
            SYS_RENAME => sys_rename(a, b as usize, c, d as usize),
            SYS_CLIPBOARD_SET => sys_clipboard_set(a, b as usize),
            SYS_CLIPBOARD_GET => sys_clipboard_get(a, b as usize),
            SYS_LSEEK => sys_lseek(a as i32, b as i64, c as usize),
            SYS_FSTAT => sys_fstat(a as i32, b),
            SYS_FTRUNCATE => sys_ftruncate(a as i32, b),
            SYS_RMDIR => sys_rmdir(a, b as usize),
            SYS_CHMOD => sys_chmod(a, b as usize, c),
            SYS_CHOWN => sys_chown(a, b as usize, c, d),
            SYS_LINK => sys_link(a, b as usize, c, d as usize),
            SYS_SYMLINK => sys_symlink(a, b as usize, c, d as usize),
            SYS_READLINK => sys_readlink(a, b as usize, c, d as usize),
            SYS_DUP => sys_dup(a as i32),
            SYS_DUP2 => sys_dup2(a as i32, b as i32),
            SYS_SPAWN_EX => sys_spawn_ex(a),
            SYS_EXEC => sys_exec(a, frame),
            SYS_SPAWN_LINUX => sys_spawn_linux(a),
            SYS_SHUTDOWN => {
                if a == 0 {
                    crate::acpi::poweroff();
                } else {
                    crate::acpi::reboot();
                }
            }
            _ => ENOSYS,
        }
    }
}

unsafe fn copy_struct<T>(ptr: u64, value: &T) -> Result<(), i32> {
    let pml4 = (*sched::current()).pml4;
    let bytes = core::slice::from_raw_parts(value as *const T as *const u8, core::mem::size_of::<T>());
    user::copy_to_user(pml4, ptr, bytes)
}

/// Zero and view the first `len` bytes of a stack scratch buffer.
///
/// The native paths used to declare `[0u8; N]`, which made LLVM emit a
/// memset of the whole buffer on every call (512 bytes for a one-byte read,
/// 4096 for a one-byte write_file).  Only the prefix is used, so only the
/// prefix has to be initialised before `vfs::read_at` / `read_user` fill it.
#[inline(always)]
unsafe fn init_prefix<'a>(raw: &'a mut [MaybeUninit<u8>], len: usize) -> &'a mut [u8] {
    let init = &mut raw[..len];
    // The caller immediately overwrites `len` bytes (read_user / read_at),
    // so the only initialisation this cast needs is a valid `u8` bit pattern.
    // A single volatile store per 8-byte word writes a legal value without
    // paying LLVM's out-of-line `memset` on every syscall; the read path then
    // overwrites the prefix it uses.  This keeps a 1-byte read from zeroing a
    // 4 KiB chunk.
    let base = init.as_mut_ptr() as *mut u8;
    let mut i = 0usize;
    while i + 8 <= len {
        core::ptr::write_volatile(base.add(i) as *mut u64, 0);
        i += 8;
    }
    while i < len {
        core::ptr::write_volatile(base.add(i), 0u8);
        i += 1;
    }
    // Every element in the prefix was just written, so the cast is sound.
    &mut *(&mut raw[..len] as *mut [MaybeUninit<u8>] as *mut [u8])
}

#[inline(never)]
unsafe fn console_write(pml4: u64, ptr: u64, len: usize) -> i64 {
    let mut buf = [0u8; 256];
    let mut done = 0usize;
    while done < len {
        let n = (len - done).min(buf.len());
        if user::read_user(pml4, ptr + done as u64, &mut buf[..n]).is_err() {
            return EFAULT;
        }
        console::write_bytes(&buf[..n]);
        done += n;
    }
    done as i64
}

#[inline(never)]
unsafe fn pipe_write(id: u16, pml4: u64, ptr: u64, len: usize) -> i64 {
    let mut buf = [0u8; crate::pipe::PIPE_SIZE];
    let mut done = 0usize;
    while done < len {
        let n = (len - done).min(buf.len());
        if user::read_user(pml4, ptr + done as u64, &mut buf[..n]).is_err() {
            return EFAULT;
        }
        let mut off = 0;
        while off < n {
            if !crate::pipe::writable(id) {
                sched::sleep_ms(1);
                continue;
            }
            let w = crate::pipe::write(id, &buf[off..n]);
            if w == 0 {
                sched::sleep_ms(1);
            }
            off += w;
        }
        done += n;
    }
    done as i64
}

/// One UDP write is one datagram.  Copy the whole payload in a single bounded
/// buffer and let the IPv4 layer fragment it; chunking here would silently turn
/// one 4000-byte datagram into several smaller ones.
unsafe fn udp_write_one(id: u16, pml4: u64, ptr: u64, len: usize) -> i64 {
    const EMSGSIZE: i64 = -90;
    if len == 0 {
        return 0;
    }
    if len > crate::net::UDP_MAX_PAYLOAD {
        return EMSGSIZE;
    }
    let mut buf = [0u8; crate::net::UDP_MAX_PAYLOAD];
    if user::read_user(pml4, ptr, &mut buf[..len]).is_err() {
        return EFAULT;
    }
    let w = crate::net::socket_send(id, &buf[..len]);
    if w == 0 {
        EAGAIN
    } else {
        w as i64
    }
}

#[inline(never)]
unsafe fn socket_write(id: u16, pml4: u64, ptr: u64, len: usize) -> i64 {
    if crate::net::socket_is_udp(id) {
        return udp_write_one(id, pml4, ptr, len);
    }
    let mut buf = [0u8; 2048];
    let mut done = 0usize;
    while done < len {
        let n = (len - done).min(buf.len());
        if user::read_user(pml4, ptr + done as u64, &mut buf[..n]).is_err() {
            return EFAULT;
        }
        let w = crate::net::socket_send(id, &buf[..n]);
        if w == 0 {
            if done == 0 {
                return EAGAIN;
            }
            break;
        }
        done += w;
        if w < n {
            break;
        }
    }
    done as i64
}

/// Write through an already-acquired descriptor description.  `sys_write`
/// and `SYS_WRITEV` share this so a batched call acquires the fd table once.
unsafe fn write_open(
    open: *mut sched::fdtable::OpenFile,
    pml4: u64,
    ptr: u64,
    len: usize,
) -> i64 {
    match (*open).kind {
        sched::fdtable::FD_CONSOLE_OUT => console_write(pml4, ptr, len),
        crate::pipe::FD_PIPE_WRITE => pipe_write((*open).pipe, pml4, ptr, len),
        crate::net::FD_SOCKET => socket_write((*open).pipe, pml4, ptr, len),
        crate::pipe::FD_FILE => file_write(open, pml4, ptr, len),
        crate::pipe::FD_UNIX => unix_write(
            (*open).pipe,
            pml4,
            ptr,
            len,
            (*open).flags & sched::fdtable::O_NONBLOCK != 0,
        ),
        crate::pipe::FD_MEMFD => memfd_write(open, pml4, ptr, len),
        crate::pipe::FD_PTY_MASTER | crate::pipe::FD_PTY_SLAVE => {
            pty_write_native(open, pml4, ptr, len)
        }
        crate::pipe::FD_DEV => dev_write(open, pml4, ptr, len),
        _ => EBADF,
    }
}

unsafe fn sys_write(fd: i32, ptr: u64, len: usize) -> i64 {
    if len == 0 {
        return 0;
    }
    if len > NATIVE_IO_MAX {
        return EINVAL;
    }
    let pml4 = (*sched::current()).pml4;
    let table = sched::peek_fdtable(sched::current());
    // Owned handle: the description is released on *every* return path below
    // (including the early returns inside `write_open`), with no manual put.
    if let Some(open) = sched::fdtable::acquire_ref(table, fd) {
        return write_open(open.as_ptr(), pml4, ptr, len);
    }
    // No table yet means the implicit console still owns fd 1/2.  Once a table
    // exists, a closed stdout must fail with EBADF instead of leaking output.
    if table.is_null() && (fd == 1 || fd == 2) {
        return console_write(pml4, ptr, len);
    }
    EBADF
}

#[inline(never)]
unsafe fn console_read(pml4: u64, ptr: u64, len: usize) -> i64 {
    let mut buf = [0u8; 256];
    let max = len.min(buf.len());
    let mut n = 0usize;
    while n < max {
        let ch = sched::wait_input();
        if ch == 0x03 {
            return EINTR;
        }
        if ch == 0x0c {
            continue;
        }
        buf[n] = ch;
        n += 1;
        if ch == b'\n' || ch == b'\r' {
            break;
        }
    }
    if user::copy_to_user(pml4, ptr, &buf[..n]).is_err() {
        return EFAULT;
    }
    n as i64
}

#[inline(never)]
unsafe fn pipe_read(id: u16, pml4: u64, ptr: u64, len: usize) -> i64 {
    let mut buf = [0u8; crate::pipe::PIPE_SIZE];
    let want = len.min(buf.len());
    loop {
        match crate::pipe::read(id, &mut buf[..want]) {
            Some(0) => return 0,
            Some(n) => {
                if user::copy_to_user(pml4, ptr, &buf[..n]).is_err() {
                    return EFAULT;
                }
                return n as i64;
            }
            None => sched::sleep_ms(2),
        }
    }
}

#[inline(never)]
unsafe fn socket_read(id: u16, pml4: u64, ptr: u64, len: usize) -> i64 {
    let mut buf = [0u8; 4096];
    let want = len.min(buf.len());
    let n = crate::net::socket_recv(id, &mut buf[..want], 60_000);
    if n == -2 {
        return EAGAIN;
    }
    if n < 0 {
        return EBADF;
    }
    if user::copy_to_user(pml4, ptr, &buf[..n as usize]).is_err() {
        return EFAULT;
    }
    n
}

/// Native file reads return up to 64 KiB per call (the Linux path already
/// uses the same bound); the VFS page-cache path copies in 4 KiB chunks, so a
/// large read costs one syscall and no large heap buffer.
const FILE_READ_CHUNK: usize = 64 * 1024;
/// Native `O_DIRECT` read window.  Whole-tree audits use a 1 MiB caller
/// buffer; this lets one syscall reach FFS2 as a contiguous run instead of
/// 256 page-cache fills.  The allocation is bounded and the call is only
/// reachable through the explicit flag.
const FILE_DIRECT_CHUNK: usize = 1024 * 1024;
/// Native file writes materialise up to 64 KiB before one VFS/mount write, so
/// a 64 KiB write is one FFS2 COW transaction instead of 32.  A 1 MiB kernel
/// heap buffer was measured slower than 64 KiB under TCG because it forces a
/// 256-page contiguous heap allocation per syscall; the commit-count win is
/// already complete at 64 KiB.
const FILE_WRITE_CHUNK: usize = 64 * 1024;
const FILE_IO_STACK: usize = 4096;

#[inline(never)]
unsafe fn file_read(open: *mut sched::fdtable::OpenFile, pml4: u64, ptr: u64, len: usize) -> i64 {
    if !sched::fdtable::file_node_valid(open) {
        return EBADF;
    }
    if ((*open).flags & sched::fdtable::O_ACCMODE) as usize == O_WRONLY {
        return EBADF;
    }
    if (*open).flags & sched::fdtable::O_DIRECT != 0 {
        // Streaming audit read: skip the page cache and its readahead.  Cap
        // by the file size so a small payload does not allocate a 1 MiB heap
        // buffer for a 20-byte file.
        let node = (*open).node;
        let off = (*open).offset;
        let size = vfs::size(node);
        if off >= size || len == 0 {
            return 0;
        }
        let want = len
            .min(FILE_DIRECT_CHUNK)
            .min((size - off).min(usize::MAX as u64) as usize);
        if want == 0 {
            return 0;
        }
        let mut buf = alloc::vec![0u8; want];
        return match vfs::read_at_uncached(node, off, &mut buf) {
            Ok(n) => {
                if user::copy_to_user(pml4, ptr, &buf[..n]).is_err() {
                    return EFAULT;
                }
                (*open).offset = off + n as u64;
                if n > 0 && !(*open).fanotify_event {
                    crate::fanotify::notify_access(node);
                }
                n as i64
            }
            Err(e) => crate::mount::errno(e),
        };
    }
    // Native file reads return up to 64 KiB per call.  Chunk the copy through
    // a 4 KiB stack buffer, exactly like the Linux `read_file_open` path: the
    // old code allocated `alloc::vec![0u8; want]` for *every* read, including
    // the 1-byte stdio/pipe reads that dominate the ABI benchmark.  The VFS
    // page-cache path already copies in 4 KiB pages, so this loses nothing and
    // keeps the heap out of the per-call path.
    let want = len.min(FILE_READ_CHUNK);
    let node = (*open).node;
    let off = (*open).offset;
    // Small reads (stdio, one-byte scans) fit one stack page and skip the
    // scratch-buffer initialisation entirely: the VFS fills the buffer before
    // it is copied out, so the only cost left is the copy itself.
    if want <= FILE_IO_STACK {
        let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); FILE_IO_STACK];
        let buf = init_prefix(&mut raw, want);
        let n = match vfs::read_at_ra(node, off, buf, &mut (*open).ra) {
            Ok(n) => n,
            Err(e) => return crate::mount::errno(e),
        };
        if n > 0 {
            if user::copy_to_user(pml4, ptr, &buf[..n]).is_err() {
                return EFAULT;
            }
            (*open).offset = off + n as u64;
            if !(*open).fanotify_event {
                crate::fanotify::notify_access(node);
            }
        }
        return n as i64;
    }
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); FILE_IO_STACK];
    let mut total = 0usize;
    while total < want {
        let chunk = (want - total).min(raw.len());
        let buf = init_prefix(&mut raw, chunk);
        let cur = off + total as u64;
        let n = match vfs::read_at_ra(node, cur, buf, &mut (*open).ra) {
            Ok(n) => n,
            // Report the VFS error, not EINVAL for every failure.  A data
            // checksum or device error is EIO; collapsing it to -1 made a
            // corrupted 245 MiB package read look like a bad argument.
            Err(e) => {
                return if total > 0 {
                    total as i64
                } else {
                    crate::mount::errno(e)
                }
            }
        };
        if n == 0 {
            break;
        }
        if user::copy_to_user(pml4, ptr + total as u64, &buf[..n]).is_err() {
            return if total > 0 { total as i64 } else { EFAULT };
        }
        total += n;
        if n < chunk {
            break;
        }
    }
    (*open).offset = off + total as u64;
    if total > 0 && !(*open).fanotify_event {
        crate::fanotify::notify_access(node);
    }
    total as i64
}

#[inline(never)]
unsafe fn file_write(
    open: *mut sched::fdtable::OpenFile,
    pml4: u64,
    ptr: u64,
    len: usize,
) -> i64 {
    if !sched::fdtable::file_node_valid(open) {
        return EBADF;
    }
    let acc = ((*open).flags & sched::fdtable::O_ACCMODE) as usize;
    if acc == O_RDONLY {
        return EBADF;
    }
    let node = (*open).node;
    let append = (*open).flags & sched::fdtable::O_APPEND != 0;
    let mut off = if append { vfs::size(node) } else { (*open).offset };
    let mut done = 0usize;
    // Small writes (stdio-sized, the common case) stay entirely on the stack.
    // Large writes still materialise up to 64 KiB so one 64 KiB write stays
    // one FFS2 COW transaction instead of 16; only that path touches the heap.
    let want = len.min(FILE_WRITE_CHUNK);
    if want <= FILE_IO_STACK {
        let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); FILE_IO_STACK];
        let dst = init_prefix(&mut raw, want);
        if user::read_user(pml4, ptr, dst).is_err() {
            return EFAULT;
        }
        match vfs::write_node_at_result(node, off, dst) {
            Ok(()) => {}
            Err(e) => return crate::mount::errno(e),
        }
        (*open).offset = off + want as u64;
        if want > 0 && !(*open).fanotify_event {
            crate::fanotify::notify_modify(node);
        }
        return want as i64;
    }
    let mut buf = alloc::vec![0u8; want];
    while done < len {
        let chunk = (len - done).min(want);
        let dst = &mut buf[..chunk];
        if user::read_user(pml4, ptr + done as u64, dst).is_err() {
            return EFAULT;
        }
        match vfs::write_node_at_result(node, off, dst) {
            Ok(()) => {}
            Err(e) => return crate::mount::errno(e),
        }
        off += chunk as u64;
        done += chunk;
    }
    (*open).offset = off;
    if done > 0 && !(*open).fanotify_event {
        crate::fanotify::notify_modify(node);
    }
    done as i64
}

// ---------------------------------------------------------------------------
// Native ABI M3: bounded batched completion ring
// ---------------------------------------------------------------------------
//
// A native task queues small operations with `SYS_RING_SUBMIT` and runs the
// whole batch in one `SYS_RING_WAIT`.  This is the io_uring shape the
// process/file API promised, kept deliberately bounded and honest:
//
//   * a task has at most `RING_PENDING` queued operations at once;
//   * an operation is *not* executed at submit time.  `SYS_RING_WAIT`
//     executes the batch with one fd-table lock acquisition for every
//     descriptor in the batch, then returns the completion count; the
//     results are collected with `SYS_RING_COMPLETIONS`;
//   * the descriptor is resolved inside the execute pass, so a `close`
//     before the wait is observed as `EBADF` (no silent pinning of a
//     description the caller already closed);
//   * each operation runs through the same `file_read`/`file_write` the
//     scalar calls use, so the bytes moved and the result codes match;
//   * the caller's buffers must stay mapped until the wait returns
//     (documented; the kernel does not pin user pages);
//   * the ring is per-task and is dropped on task exit.
//
// What this saves is per-call trap/entry work and the per-call fd-table
// lock: 16 one-byte reads cost one trap, one lock, and one batched result
// copy instead of 16 of each.  It is not a device-queue: operations still
// complete synchronously inside the waiting syscall.

const RING_PENDING: usize = 64;
const RING_DRAIN: usize = 64;

/// `op` values accepted by `SYS_RING_SUBMIT`.
pub const RING_OP_READ: u64 = 1;
pub const RING_OP_WRITE: u64 = 2;
/// `RING_OP_FSTAT`: copies the 16-byte native `Stat` into `buf`.
pub const RING_OP_FSTAT: u64 = 3;

/// One completion record, `repr(C)`, 16 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NativeCompl {
    /// Caller tag echoed from submit.
    pub token: u64,
    /// Bytes transferred, or a negative native errno.
    pub result: i64,
}

#[derive(Clone, Copy)]
struct RingOp {
    kind: u8,
    fd: i32,
    token: u64,
    ptr: u64,
    len: usize,
}

impl RingOp {
    const fn empty() -> Self {
        RingOp {
            kind: 0,
            fd: -1,
            token: 0,
            ptr: 0,
            len: 0,
        }
    }
}

struct RingState {
    /// Queued operations awaiting `SYS_RING_WAIT`.
    n: usize,
    ops: [RingOp; RING_PENDING],
    /// Completions awaiting `SYS_RING_COMPLETIONS`.
    dn: usize,
    drain: [NativeCompl; RING_DRAIN],
}

const EMPTY_RING: RingState = RingState {
    n: 0,
    ops: [RingOp::empty(); RING_PENDING],
    dn: 0,
    drain: [NativeCompl { token: 0, result: 0 }; RING_DRAIN],
};

static RING_LOCK: crate::sync::IrqSpinLock = crate::sync::IrqSpinLock::new();
static mut RING: RingState = EMPTY_RING;

#[inline]
unsafe fn ring_state() -> &'static mut RingState {
    &mut *core::ptr::addr_of_mut!(RING)
}

/// Drop a task's queued operations and undrained completions.
pub unsafe fn native_ring_forget_task(_slot: u32) {
    let _g = RING_LOCK.lock();
    let r = ring_state();
    r.n = 0;
    r.dn = 0;
}

unsafe fn sys_ring_submit(fd: i32, op: u64, buf: u64, len: usize, token: u64) -> i64 {
    let kind = match op {
        RING_OP_READ => 1u8,
        RING_OP_WRITE => 2u8,
        RING_OP_FSTAT => 3u8,
        _ => return EINVAL,
    };
    let t = sched::current();
    if t.is_null() || (*t).abi != 0 || (*t).user == 0 {
        return EINVAL;
    }
    if kind != 3 && len > NATIVE_IO_MAX {
        return EINVAL;
    }
    let _g = RING_LOCK.lock();
    let r = ring_state();
    if r.n >= RING_PENDING {
        return EAGAIN;
    }
    r.ops[r.n] = RingOp {
        kind,
        fd,
        token,
        ptr: buf,
        len,
    };
    r.n += 1;
    0
}

/// Execute the queued batch.  Returns `(executed, completions_now)`.
///
/// The whole batch is executed under one `RING_LOCK` so the per-operation
/// result bookkeeping is not re-locked; descriptor resolution takes the
/// fd-table lock per operation (the table is protected by its own lock and
/// `read_open` must not run under it), which is the one piece of per-op cost
/// the ring cannot remove without duplicating the fd-table internals.
unsafe fn sys_ring_wait(_min_complete: usize, timeout_ms: u32) -> i64 {
    let t = sched::current();
    if t.is_null() || (*t).abi != 0 {
        return EINVAL;
    }
    let pml4 = (*t).pml4;
    let table = sched::peek_fdtable(t);
    // Drain first: a previous batch's results are what `WAIT` reports.
    let already = {
        let _g = RING_LOCK.lock();
        ring_state().dn
    };
    if already > 0 {
        return already as i64;
    }
    let batch;
    {
        let _g = RING_LOCK.lock();
        let r = ring_state();
        batch = r.n;
        if batch == 0 {
            drop(_g);
            // Nothing queued: this is the poll/deadline form.  Bounded wait
            // (60 s) with a 1 ms retry, like the other native blocking calls.
            if timeout_ms == 0 {
                return 0;
            }
            let deadline = crate::pit::ticks().saturating_add(timeout_ms.min(60_000) as u64);
            while crate::pit::ticks() < deadline {
                if crate::native_sig::pending() {
                    return EINTR;
                }
                sched::sleep_ms(1);
            }
            return 0;
        }
    }
    // Resolve every descriptor with one fd-table critical section, then run
    // the copies outside it.  A batch of 16 one-byte reads therefore pays one
    // fd-table lock/unlock instead of 16; the per-operation work left is the
    // same `read_open` the scalar syscall uses.
    let mut opens: [*mut sched::fdtable::OpenFile; RING_PENDING] =
        [core::ptr::null_mut(); RING_PENDING];
    let mut ops = [RingOp::empty(); RING_PENDING];
    for i in 0..batch {
        let _g = RING_LOCK.lock();
        ops[i] = ring_state().ops[i];
    }
    {
        let mut batch_fds = [0i32; RING_PENDING];
        for i in 0..batch {
            batch_fds[i] = ops[i].fd;
        }
        sched::fdtable::acquire_many(table, &batch_fds[..batch], &mut opens[..batch]);
    }
    for i in 0..batch {
        let op = ops[i];
        let open = opens[i];
        let result = if open.is_null() {
            EBADF
        } else {
            let r = match op.kind {
                1 => read_open(open, pml4, op.ptr, op.len),
                2 => write_open(open, pml4, op.ptr, op.len),
                _ => {
                    let mut st = Stat {
                        size: vfs::size((*open).node) as u64,
                        kind: if vfs::is_dir((*open).node) { 1 } else { 0 },
                        _pad: 0,
                    };
                    let bytes = core::slice::from_raw_parts(
                        &st as *const Stat as *const u8,
                        core::mem::size_of::<Stat>(),
                    );
                    if user::copy_to_user(pml4, op.ptr, bytes).is_err() {
                        EFAULT
                    } else {
                        0
                    }
                }
            };
            sched::fdtable::open_put(open);
            r
        };
        let _g = RING_LOCK.lock();
        let r = ring_state();
        if r.dn < RING_DRAIN {
            r.drain[r.dn] = NativeCompl {
                token: op.token,
                result,
            };
            r.dn += 1;
        }
    }
    let _g = RING_LOCK.lock();
    let r = ring_state();
    r.n = 0;
    r.dn as i64
}

/// Copy up to `max` completions into the caller's array and remove them.
unsafe fn sys_ring_completions(out: u64, max: usize) -> i64 {
    if max == 0 {
        return 0;
    }
    if out == 0 {
        return EFAULT;
    }
    let t = sched::current();
    if t.is_null() {
        return EINVAL;
    }
    let pml4 = (*t).pml4;
    let mut buf = [0u8; RING_DRAIN * 16];
    let n;
    {
        let _g = RING_LOCK.lock();
        let r = ring_state();
        n = r.dn.min(max).min(RING_DRAIN);
        for i in 0..n {
            buf[i * 16..i * 16 + 8].copy_from_slice(&r.drain[i].token.to_le_bytes());
            buf[i * 16 + 8..i * 16 + 16].copy_from_slice(&r.drain[i].result.to_le_bytes());
        }
        let left = r.dn - n;
        for i in 0..left {
            r.drain[i] = r.drain[n + i];
        }
        r.dn = left;
    }
    if user::copy_to_user(pml4, out, &buf[..n * 16]).is_err() {
        return EFAULT;
    }
    n as i64
}

/// Translate a driver-core (Linux-numbered) error into the native table.
///
/// `unix_socket`, `memfd`, `pty`, `devfs` and `drm` are shared with the Linux
/// ABI and return Linux errno values.  The native ABI has its own small table
/// (`docs/SYSCALL_ABI.md`), so every shared-core result crosses this boundary.
fn native_err(e: i64) -> i64 {
    if e >= 0 {
        return e;
    }
    match -e {
        1 => EACCES,   // EPERM
        2 => ENOENT,
        5 => EINVAL,   // EIO has no native number
        6 => ENODEV,   // ENXIO
        9 => EBADF,
        11 => EAGAIN,
        12 => ENOMEM,
        13 => EACCES,
        14 => EFAULT,
        16 => EAGAIN,  // EBUSY has no native number
        19 => ENODEV,
        22 => EINVAL,
        25 => EINVAL,  // ENOTTY has no native number
        28 => ENOMEM,  // ENOSPC
        32 => EINVAL,  // EPIPE has no native number
        _ => EINVAL,
    }
}

#[inline(never)]
unsafe fn unix_read(id: u16, pml4: u64, ptr: u64, len: usize, nonblock: bool) -> i64 {
    if len == 0 {
        return 0;
    }
    let want = len.min(64 * 1024);
    match crate::unix_socket::recv(id, want, nonblock) {
        Ok(Some(seg)) => {
            // read(2) has no ancillary buffer, so received descriptors are
            // closed exactly as Linux does.
            for passed in seg.fds {
                sched::fdtable::open_put(passed);
            }
            if seg.eof && seg.data.is_empty() {
                return 0;
            }
            if user::copy_to_user(pml4, ptr, &seg.data).is_err() {
                return EFAULT;
            }
            seg.data.len() as i64
        }
        Ok(None) => EAGAIN,
        Err(e) => native_err(e as i64),
    }
}

#[inline(never)]
unsafe fn unix_write(id: u16, pml4: u64, ptr: u64, len: usize, nonblock: bool) -> i64 {
    // One segment per 64 KiB (the AF_UNIX stream limit) also keeps a 1 MiB
    // write inside the 64-segment queue bound instead of producing 512
    // two-kilobyte segments.
    let chunk = len.min(64 * 1024);
    let mut buf: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    if buf.try_reserve_exact(chunk).is_err() {
        return ENOMEM;
    }
    buf.resize(chunk, 0);
    let mut done = 0usize;
    while done < len {
        let n = (len - done).min(chunk);
        if user::read_user(pml4, ptr + done as u64, &mut buf[..n]).is_err() {
            return EFAULT;
        }
        let mut nofds: alloc::vec::Vec<*mut sched::fdtable::OpenFile> =
            alloc::vec::Vec::new();
        match crate::unix_socket::send(id, None, &buf[..n], &mut nofds, nonblock) {
            Ok(w) => {
                if w == 0 {
                    break;
                }
                done += w;
            }
            Err(e) => {
                if done == 0 {
                    return native_err(e as i64);
                }
                break;
            }
        }
    }
    done as i64
}

#[inline(never)]
unsafe fn memfd_read(
    open: *mut sched::fdtable::OpenFile,
    pml4: u64,
    ptr: u64,
    len: usize,
) -> i64 {
    let id = (*open).pipe;
    let want = len.min(FILE_READ_CHUNK);
    let mut raw = [MaybeUninit::<u8>::uninit(); FILE_IO_STACK];
    let mut total = 0usize;
    while total < want {
        let chunk = (want - total).min(raw.len());
        let buf = init_prefix(&mut raw, chunk);
        match crate::memfd::read(id, (*open).offset, buf) {
            Ok(0) => break,
            Ok(n) => {
                if user::copy_to_user(pml4, ptr + total as u64, &buf[..n]).is_err() {
                    return EFAULT;
                }
                (*open).offset = (*open).offset.saturating_add(n as u64);
                total += n;
                if n < chunk {
                    break;
                }
            }
            Err(e) => return native_err(e as i64),
        }
    }
    total as i64
}

#[inline(never)]
unsafe fn memfd_write(
    open: *mut sched::fdtable::OpenFile,
    pml4: u64,
    ptr: u64,
    len: usize,
) -> i64 {
    let id = (*open).pipe;
    let mut done = 0usize;
    let mut raw = [MaybeUninit::<u8>::uninit(); 2048];
    let mut big: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    while done < len {
        let chunk = (len - done).min(FILE_WRITE_CHUNK);
        if chunk <= raw.len() {
            let buf = init_prefix(&mut raw, chunk);
            if user::read_user(pml4, ptr + done as u64, buf).is_err() {
                return EFAULT;
            }
            match crate::memfd::write(id, (*open).offset, buf) {
                Ok(0) => break,
                Ok(n) => {
                    (*open).offset = (*open).offset.saturating_add(n as u64);
                    done += n;
                }
                Err(e) => return native_err(e as i64),
            }
        } else {
            if big.try_reserve_exact(chunk.saturating_sub(big.len())).is_err() {
                return ENOMEM;
            }
            big.resize(chunk, 0);
            if user::read_user(pml4, ptr + done as u64, &mut big).is_err() {
                return EFAULT;
            }
            match crate::memfd::write(id, (*open).offset, &big) {
                Ok(0) => break,
                Ok(n) => {
                    (*open).offset = (*open).offset.saturating_add(n as u64);
                    done += n;
                }
                Err(e) => return native_err(e as i64),
            }
        }
    }
    done as i64
}

#[inline(never)]
unsafe fn dev_read(
    open: *mut sched::fdtable::OpenFile,
    pml4: u64,
    ptr: u64,
    len: usize,
) -> i64 {
    let acc = (*open).flags & sched::fdtable::O_ACCMODE;
    let nb = (*open).flags & sched::fdtable::O_NONBLOCK != 0;
    let mut offset = (*open).offset;
    let r = crate::devfs::read((*open).pipe, acc, &mut offset, nb, pml4, ptr, len);
    (*open).offset = offset;
    native_err(r)
}

#[inline(never)]
unsafe fn dev_write(
    open: *mut sched::fdtable::OpenFile,
    pml4: u64,
    ptr: u64,
    len: usize,
) -> i64 {
    let acc = (*open).flags & sched::fdtable::O_ACCMODE;
    native_err(crate::devfs::write((*open).pipe, acc, pml4, ptr, len))
}

/// Translate the PTY core's Linux errno subset into the native table.  The
/// PTY layer is shared with the Linux ABI, whose EINTR/EAGAIN/EFAULT values
/// differ; EIO (-5) stays as documented for terminal hangup.
fn map_pty_result(r: i64) -> i64 {
    match r {
        -4 => EINTR,       // Linux EINTR -> native EINTR (-7)
        -11 => EAGAIN,     // Linux EAGAIN -> native EAGAIN (-6)
        -14 => EFAULT,     // Linux EFAULT -> native EFAULT (-5)
        other => other,
    }
}

#[inline(never)]
unsafe fn pty_read_native(
    open: *mut sched::fdtable::OpenFile,
    pml4: u64,
    ptr: u64,
    len: usize,
) -> i64 {
    let kind = (*open).kind;
    let id = (*open).pipe;
    if (*open).flags & sched::fdtable::O_ACCMODE == sched::fdtable::O_WRONLY {
        return EBADF;
    }
    let master = kind == crate::pipe::FD_PTY_MASTER;
    if !master {
        let gate = crate::native_sig::background_gate(id, false);
        if gate < 0 {
            return gate;
        }
    }
    let nonblock = (*open).flags & sched::fdtable::O_NONBLOCK != 0;
    let mut buf = [0u8; 4096];
    let n = len.min(buf.len());
    map_pty_result(unsafe {
        crate::pty::read(id, master, &mut buf[..n], pml4, ptr, nonblock)
    })
}

#[inline(never)]
unsafe fn pty_write_native(
    open: *mut sched::fdtable::OpenFile,
    pml4: u64,
    ptr: u64,
    len: usize,
) -> i64 {
    let kind = (*open).kind;
    let id = (*open).pipe;
    if (*open).flags & sched::fdtable::O_ACCMODE == 0 {
        return EBADF;
    }
    let master = kind == crate::pipe::FD_PTY_MASTER;
    if !master {
        let gate = crate::native_sig::background_gate(id, true);
        if gate < 0 {
            return gate;
        }
    }
    let nonblock = (*open).flags & sched::fdtable::O_NONBLOCK != 0;
    let mut buf = [0u8; 4096];
    let n = len.min(buf.len());
    if user::read_user(pml4, ptr, &mut buf[..n]).is_err() {
        return EFAULT;
    }
    map_pty_result(unsafe { crate::pty::write(id, master, &buf[..n], nonblock) })
}

/// Read through an already-acquired descriptor description.  `sys_read` and
/// `SYS_READV` share this so a batched call acquires the fd table once.
unsafe fn read_open(
    open: *mut sched::fdtable::OpenFile,
    pml4: u64,
    ptr: u64,
    len: usize,
) -> i64 {
    match (*open).kind {
        sched::fdtable::FD_CONSOLE_IN => console_read(pml4, ptr, len),
        crate::pipe::FD_PIPE_READ => pipe_read((*open).pipe, pml4, ptr, len),
        crate::net::FD_SOCKET => socket_read((*open).pipe, pml4, ptr, len),
        crate::pipe::FD_FILE => file_read(open, pml4, ptr, len),
        crate::pipe::FD_UNIX => unix_read(
            (*open).pipe,
            pml4,
            ptr,
            len,
            (*open).flags & sched::fdtable::O_NONBLOCK != 0,
        ),
        crate::pipe::FD_MEMFD => memfd_read(open, pml4, ptr, len),
        crate::pipe::FD_PTY_MASTER | crate::pipe::FD_PTY_SLAVE => {
            pty_read_native(open, pml4, ptr, len)
        }
        crate::pipe::FD_DEV => dev_read(open, pml4, ptr, len),
        _ => EBADF,
    }
}

unsafe fn sys_read(fd: i32, ptr: u64, len: usize) -> i64 {
    if len == 0 {
        return 0;
    }
    if len > NATIVE_IO_MAX {
        return EINVAL;
    }
    let pml4 = (*sched::current()).pml4;
    let table = sched::peek_fdtable(sched::current());
    if let Some(open) = sched::fdtable::acquire_ref(table, fd) {
        return read_open(open.as_ptr(), pml4, ptr, len);
    }
    if table.is_null() && fd == 0 {
        return console_read(pml4, ptr, len);
    }
    EBADF
}

/// Native `open` argument compatibility.
///
/// The documented order is `(path_ptr, path_len)` in rdi/rsi.  The pre-fix
/// dispatch consumed rsi/rdx, and a couple of in-tree stress probes still use
/// `(0, path_ptr, path_len)`.  A null rdi is never a valid user path, so it is
/// an unambiguous sentinel for the legacy order.
unsafe fn sys_open_compat(path_ptr: u64, path_len: u64, third: u64) -> i64 {
    if path_ptr == 0 && path_len >= user::USER_BASE {
        // Legacy order (0, path, length) predates open flags.
        sys_open(path_len, third as usize, 0)
    } else {
        // Current order: (path, length, flags).
        sys_open(path_ptr, path_len as usize, third as usize)
    }
}

unsafe fn native_install_kind(kind: u8, id: u16, node: u32, status: u32, cloexec: u32) -> i64 {
    let table = sched::task_fdtable(sched::current());
    if table.is_null() {
        sched::fdtable::release_kind(kind, id);
        return ENOMEM;
    }
    let open = sched::fdtable::open_new(kind, id, node, status);
    if open.is_null() {
        sched::fdtable::release_kind(kind, id);
        return ENOMEM;
    }
    match sched::fdtable::alloc(table, open, cloexec, sched::fdtable::FD_MIN_ALLOC) {
        Ok(fd) => fd as i64,
        Err(e) => {
            sched::fdtable::open_put(open);
            fd_err(e)
        }
    }
}

/// Install a PTY/device description as a native descriptor.  The caller
/// already owns one PTY reference (master or slave); it is consumed here.
unsafe fn install_pty_fd(kind: u8, id: u16, flags: usize) -> i64 {
    let table = sched::task_fdtable(sched::current());
    if table.is_null() {
        sched::fdtable::release_kind(kind, id);
        return ENOMEM;
    }
    let acc = (flags & O_ACCMODE) as u32;
    let mut oflags = acc;
    if flags & O_APPEND != 0 {
        oflags |= sched::fdtable::O_APPEND;
    }
    if flags & O_NONBLOCK != 0 {
        oflags |= sched::fdtable::O_NONBLOCK;
    }
    let open = sched::fdtable::open_new(kind, id, 0, oflags);
    if open.is_null() {
        sched::fdtable::release_kind(kind, id);
        return ENOMEM;
    }
    let cloexec = if flags & O_CLOEXEC != 0 {
        sched::fdtable::FD_CLOEXEC
    } else {
        0
    };
    match sched::fdtable::alloc(table, open, cloexec, sched::fdtable::FD_MIN_ALLOC) {
        Ok(fd) => fd as i64,
        Err(e) => {
            sched::fdtable::open_put(open);
            fd_err(e)
        }
    }
}

/// POSIX controlling-terminal acquisition for a native session leader that
/// opens a tty without O_NOCTTY.  Mirrors `linux::maybe_acquire_ctty`.
unsafe fn maybe_acquire_ctty_native(id: u16, flags: usize) {
    if flags & O_NOCTTY != 0 {
        return;
    }
    let pid = sched::current_pid();
    let sid = sched::get_session(pid);
    if sid == 0 || sid != pid {
        return;
    }
    if crate::pty::session_ctty(sid).is_some() {
        return;
    }
    let _ = crate::pty::set_ctty(id, sid, sched::get_pgid(pid));
}

/// `/dev/ptmx`, `/dev/pts/ptmx`, `/dev/pts/N` and `/dev/tty` are handled here
/// before VFS lookup because the PTY slave names are dynamic.  `None` means
/// the path is not a terminal path and the normal VFS open continues.
unsafe fn native_open_pty(path: &str, flags: usize) -> Option<i64> {
    let static_ptmx = path == "/dev/ptmx" || path == "/dev/pts/ptmx";
    let slave_num = path
        .strip_prefix("/dev/pts/")
        .and_then(|rest| rest.parse::<u16>().ok());
    let dev_tty = path == "/dev/tty";
    if !static_ptmx && slave_num.is_none() && !dev_tty {
        return None;
    }
    if flags & O_DIRECTORY != 0 {
        return Some(ENOTDIR);
    }
    let acc = flags & O_ACCMODE;
    if acc == O_ACCMODE {
        return Some(EINVAL);
    }
    if static_ptmx {
        let Some(id) = crate::pty::create_master() else {
            return Some(ENOMEM);
        };
        // A PTY master is not a terminal and can never become a session's
        // controlling terminal.  Auto-acquiring here made a session-leader
        // driver own the slave; its later forkpty child then ran setsid() and
        // TIOCSCTTY(), which failed with EPERM before exec.  Only a slave open
        // may auto-acquire a controlling terminal.
        return Some(install_pty_fd(crate::pipe::FD_PTY_MASTER, id, flags));
    }
    if let Some(n) = slave_num {
        if !crate::pty::open_slave(n) {
            return Some(ENOENT);
        }
        maybe_acquire_ctty_native(n, flags);
        return Some(install_pty_fd(crate::pipe::FD_PTY_SLAVE, n, flags));
    }
    // /dev/tty: the session's controlling terminal, or ENXIO.
    let sid = sched::get_session(sched::current_pid());
    let Some((id, _fg)) = crate::pty::session_ctty(sid) else {
        return Some(ENXIO);
    };
    if !crate::pty::open_slave(id) {
        return Some(ENXIO);
    }
    Some(install_pty_fd(crate::pipe::FD_PTY_SLAVE, id, flags))
}

unsafe fn sys_open(ptr: u64, len: usize, flags: usize) -> i64 {
    if flags & !O_VALID != 0 {
        return EINVAL;
    }
    let acc = flags & O_ACCMODE;
    if acc == O_ACCMODE {
        return EINVAL;
    }
    if flags & O_NO_SYMLINKS != 0 && flags & O_CREAT != 0 {
        // Creation resolves through the parent helper, which follows
        // symlinks; refuse the combination rather than weaken the guarantee.
        return EINVAL;
    }
    let pml4 = (*sched::current()).pml4;
    let pathbuf = match user::read_user_path(pml4, ptr, len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let path = match core::str::from_utf8(&pathbuf[..len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    if let Some(r) = native_open_pty(path, flags) {
        return r;
    }
    if flags & O_CREAT != 0 && flags & O_NOFOLLOW != 0 {
        if let Ok(link) = vfs::lookup_nofollow_result(path) {
            if vfs::is_symlink(link) {
                return ELOOP;
            }
        }
    }
    let idx = if flags & O_CREAT != 0 {
        let r = if flags & O_EXCL != 0 {
            vfs::create_file_exclusive_result(path, 0o666)
        } else {
            vfs::create_file_mode_result(path, 0o666)
        };
        match r {
            Ok(i) => i,
            Err(e) => return crate::mount::errno(e),
        }
    } else {
        let r = if flags & O_NO_SYMLINKS != 0 {
            vfs::lookup_nosymlink_result(path)
        } else if flags & O_NOFOLLOW != 0 {
            vfs::lookup_nofollow_result(path)
        } else {
            vfs::lookup_result(path)
        };
        match r {
            Ok(i) => i,
            Err(e) => return crate::mount::errno(e),
        }
    };
    if flags & O_NOFOLLOW != 0 && vfs::is_symlink(idx) {
        return ELOOP;
    }
    let is_dir = vfs::is_dir(idx);
    if is_dir {
        if flags & O_DIRECTORY == 0 {
            return EISDIR;
        }
    } else if flags & O_DIRECTORY != 0 {
        return ENOTDIR;
    }
    if acc != O_WRONLY {
        if let Err(e) = vfs::check_node_access(idx, vfs::MAY_READ) {
            return crate::mount::errno(e);
        }
    }
    if acc != O_RDONLY {
        if let Err(e) = vfs::check_node_access(idx, vfs::MAY_WRITE) {
            return crate::mount::errno(e);
        }
    }
    if vfs::node_is_dev(idx) {
        // Synthetic devtmpfs node.  PTY paths are handled before VFS lookup;
        // DRM/evdev/console nodes become native `FD_DEV` descriptions so
        // read/poll/ioctl use the shared driver core.
        if is_dir {
            return EISDIR;
        }
        let Some(id) = vfs::node_dev_id(idx) else {
            return ENODEV;
        };
        let Some(d) = crate::devfs::info(id as u16) else {
            return ENODEV;
        };
        if d.role == crate::devfs::ROLE_TTY {
            // `/dev/tty` resolves through native_open_pty; a bare node with
            // no controlling terminal is ENXIO.
            return ENXIO;
        }
        if d.role == crate::devfs::ROLE_PTMX {
            let Some(pty) = crate::pty::create_master() else {
                return ENOMEM;
            };
            return install_pty_fd(crate::pipe::FD_PTY_MASTER, pty, flags);
        }
        if flags & O_DIRECTORY != 0 {
            return ENOTDIR;
        }
        if d.role == crate::devfs::ROLE_EVDEV && !crate::evdev::present(d.evdev) {
            return ENODEV;
        }
        let table = sched::task_fdtable(sched::current());
        if table.is_null() {
            return ENOMEM;
        }
        let mut oflags = acc as u32;
        if flags & O_APPEND != 0 {
            oflags |= sched::fdtable::O_APPEND;
        }
        if flags & O_NONBLOCK != 0 {
            oflags |= sched::fdtable::O_NONBLOCK;
        }
        // Preserve the driver's errno (e.g. EBUSY from the exclusive ALSA PCM
        // substream) instead of reporting every failed device open as ENOMEM.
        let open = match sched::fdtable::open_new_result(
            crate::pipe::FD_DEV,
            id as u16,
            idx,
            oflags,
        ) {
            Ok(p) => p,
            // `open_new_result` reports the Linux ENOMEM value; the native
            // table spells ENOMEM as -2.  Every other driver errno (EBUSY,
            // ENODEV, ...) is shared with the native table.
            Err(-12) => return ENOMEM,
            Err(e) => return e,
        };
        if open.is_null() {
            return ENOMEM;
        }
        if d.role == crate::devfs::ROLE_EVDEV {
            // Each open sees only events that arrive after open(2).
            (*open).offset = crate::evdev::current_seq(d.evdev);
        }
        let cloexec = if flags & O_CLOEXEC != 0 {
            sched::fdtable::FD_CLOEXEC
        } else {
            0
        };
        return match sched::fdtable::alloc(table, open, cloexec, sched::fdtable::FD_MIN_ALLOC) {
            Ok(fd) => fd as i64,
            Err(e) => {
                sched::fdtable::open_put(open);
                fd_err(e)
            }
        };
    }
    if flags & O_TRUNC != 0 {
        if is_dir {
            return EISDIR;
        }
        if acc == O_RDONLY {
            return EACCES;
        }
        if let Err(e) = vfs::truncate_node_result(idx, 0) {
            return crate::mount::errno(e);
        }
    }
    let mut oflags = acc as u32;
    if flags & O_APPEND != 0 {
        oflags |= sched::fdtable::O_APPEND;
    }
    if flags & O_DIRECT != 0 {
        oflags |= sched::fdtable::O_DIRECT;
    }
    let table = sched::task_fdtable(sched::current());
    if table.is_null() {
        return ENOMEM;
    }
    let open = sched::fdtable::open_new(crate::pipe::FD_FILE, 0, idx, oflags);
    if open.is_null() {
        return ENOMEM;
    }
    let cloexec = if flags & O_CLOEXEC != 0 {
        sched::fdtable::FD_CLOEXEC
    } else {
        0
    };
    match sched::fdtable::alloc(table, open, cloexec, sched::fdtable::FD_MIN_ALLOC) {
        Ok(fd) => {
            crate::fanotify::notify_open(idx);
            fd as i64
        }
        Err(e) => {
            sched::fdtable::open_put(open);
            fd_err(e)
        }
    }
}

unsafe fn sys_close(fd: i32) -> i64 {
    let table = sched::peek_fdtable(sched::current());
    if table.is_null() {
        // No table has been created, so only the implicit stdio fds exist.
        return if (0..=2).contains(&fd) { 0 } else { EBADF };
    }
    match sched::fdtable::close(table, fd) {
        Ok(()) => {
            // A registered poll set pins the description; closing the
            // descriptor must make the entry report POLLNVAL and drop the pin.
            native_pollset_invalidate((*sched::current()).pml4, fd);
            0
        }
        Err(e) => fd_err(e),
    }
}

/// Address-space owner for process-wide fields (`brk`, mmap cursor,
/// framebuffer flag).  Native threads share the leader's address space, so a
/// thread syscall must update the leader's copy or two threads can allocate
/// overlapping mmap ranges.
#[inline]
unsafe fn mm_task() -> *mut sched::Task {
    let t = sched::current();
    if !t.is_null() && (*t).abi == 0 && (*t).thread != 0 {
        if let Some(leader) = sched::task_mut((*t).tgid) {
            if (*leader).used != 0 {
                return leader;
            }
        }
    }
    t
}

/// Build the full user register image for a fork child from the parent's
/// saved syscall frame.  The child resumes at the same instruction with
/// `rax = 0`.
unsafe fn fork_child_regs(f: &NativeRegs) -> sched::UserRegs {
    sched::UserRegs {
        rax: 0,
        rbx: f.rbx,
        rcx: f.rcx,
        rdx: f.rdx,
        rsi: f.rsi,
        rdi: f.rdi,
        rbp: f.rbp,
        r8: f.r8,
        r9: f.r9,
        r10: f.r10,
        r11: f.r11,
        r12: f.r12,
        r13: f.r13,
        r14: f.r14,
        r15: f.r15,
        rip: f.user_rip,
        rsp: f.user_rsp,
        rflags: f.rflags,
    }
}

/// `SYS_FORK` (83): COW clone of the calling native process.
///
/// Failure is atomic: the child address space, task slot, kernel stack and
/// descriptor table are all acquired before the child is enqueued.  On
/// success the parent returns the child pid and the child returns 0 from the
/// same syscall.  A native worker may fork: the child contains only the
/// calling thread and its process parent is the caller's `tgid`.  Interrupts
/// are disabled around the COW walk because ring-3 tasks are BSP-pinned.
unsafe fn sys_fork(f: &mut NativeRegs) -> i64 {
    let src = sched::current();
    if src.is_null() || (*src).user == 0 || (*src).abi != 0 {
        return EINVAL;
    }
    // POSIX allows a worker to fork; the child contains only the calling
    // thread and its process parent is the caller's tgid.  Other native
    // threads are BSP-pinned, so disabling interrupts around the COW clone is
    // enough to keep them from touching the page tables mid-walk.
    let flags = crate::cpu::save_and_disable();
    let ret = sys_fork_inner(f, src);
    crate::cpu::restore_flags(flags);
    ret
}

unsafe fn sys_fork_inner(f: &mut NativeRegs, src: *mut sched::Task) -> i64 {
    // A DRM shared mapping has no per-address-space clone hook: the buffer's
    // ownership record belongs to the parent, so a forked child could outlive
    // the pages.  Refuse instead of corrupting the buffer.
    if crate::drm::pml4_has_mappings((*src).pml4) {
        return ENODEV;
    }
    let Some(sig_state) = sched::clone_native_sig_state(src) else {
        return ENOMEM;
    };
    let space = match crate::vmm::fork_address_space((*src).pml4) {
        Some(s) => s,
        None => {
            if sig_state != 0 {
                crate::linux::free_sig_state(sig_state);
            }
            return ENOMEM;
        }
    };
    if !crate::memfd::clone_space_refs((*src).pml4, space.pml4) {
        crate::user::destroy_address_space(space.pml4);
        if sig_state != 0 {
            crate::linux::free_sig_state(sig_state);
        }
        return ENOMEM;
    }
    let parent = (*src).tgid;
    let regs = fork_child_regs(f);
    let Some(pid) = sched::create_native_fork(
        src,
        space.pml4,
        space.vdso_pa,
        &regs,
        parent,
        sig_state,
    ) else {
        // destroy_address_space releases the memfd references and COW frames.
        crate::user::destroy_address_space(space.pml4);
        if sig_state != 0 {
            crate::linux::free_sig_state(sig_state);
        }
        return ENOMEM;
    };
    crate::user::publish_vdso(pid, space.vdso_pa, parent);
    pid as i64
}

/// `SYS_THREAD_CREATE` (84): create a native thread sharing the caller's
/// address space and descriptor table.  `stack_top` must be 16-byte aligned
/// and point into a writable native user page; the kernel starts the thread
/// at `entry` with `rdi = arg`, `rsp = stack_top - 8` and
/// `fs_base = tls_base`.
unsafe fn sys_thread_create(entry: u64, arg: u64, stack_top: u64, tls_base: u64) -> i64 {
    let src = sched::current();
    if src.is_null() || (*src).user == 0 || (*src).abi != 0 {
        return EINVAL;
    }
    if entry < user::USER_BASE || entry >= user::USER_LIMIT {
        return EINVAL;
    }
    if stack_top <= user::USER_BASE + 64 || stack_top >= user::USER_LIMIT {
        return EINVAL;
    }
    if stack_top & 0xf != 0 {
        return EINVAL;
    }
    let pml4 = (*src).pml4;
    // Entry must be a user executable page.
    match crate::vmm::walk(pml4, entry) {
        Some(e) if e & crate::vmm::PRESENT != 0
            && e & crate::vmm::USER != 0
            && e & crate::vmm::NX == 0 => {}
        _ => return EINVAL,
    }
    // The first stack page (the one holding the initial return context) must
    // be present+writable or a writable demand-zero marker.
    let rsp = stack_top - 8;
    let Some(pte) = crate::vmm::leaf_pte_ptr(pml4, rsp & !0xfff) else {
        return EINVAL;
    };
    let e = *pte;
    let writable = if e & crate::vmm::PRESENT != 0 {
        e & crate::vmm::WRITE != 0
    } else {
        e & crate::vmm::ZERO != 0 && e & crate::vmm::WRITE != 0
    };
    if !writable {
        return EINVAL;
    }
    if tls_base != 0 {
        if tls_base >= user::USER_LIMIT {
            return EINVAL;
        }
        if crate::vmm::leaf_pte_ptr(pml4, tls_base & !0xfff).is_none() {
            return EINVAL;
        }
    }
    let Some(sig_state) = sched::clone_native_sig_state(src) else {
        return ENOMEM;
    };
    match sched::create_native_thread(src, entry, arg, rsp, tls_base, sig_state) {
        Some(tid) => tid as i64,
        None => {
            if sig_state != 0 {
                crate::linux::free_sig_state(sig_state);
            }
            ENOMEM
        }
    }
}

/// `SYS_THREAD_JOIN` (85): block until `tid` exits, write its i32 exit code
/// (when `status_ptr != 0`) and reap the thread slot.  Only a thread of the
/// caller's own process can be joined, once.
unsafe fn sys_thread_join_inner(tid: u32, status_ptr: u64, timeout_ms: u64) -> i64 {
    let src = sched::current();
    if src.is_null() || (*src).user == 0 || (*src).abi != 0 {
        return EINVAL;
    }
    let tgid = (*src).tgid;
    loop {
        match sched::native_thread_wait(tgid, tid, timeout_ms) {
            sched::NativeThreadWait::Missing => return ESRCH,
            sched::NativeThreadWait::Busy => return EDEADLK,
            sched::NativeThreadWait::TimedOut => return ETIMEDOUT,
            sched::NativeThreadWait::Interrupted => return EINTR,
            sched::NativeThreadWait::Info(info) => {
                if info.detached {
                    return EINVAL;
                }
                if info.zombie {
                    if status_ptr != 0 {
                        let pml4 = (*src).pml4;
                        if user::copy_to_user(
                            pml4,
                            status_ptr,
                            &info.code.to_le_bytes(),
                        )
                        .is_err()
                        {
                            return EFAULT;
                        }
                    }
                    sched::reap(info.slot);
                    return 0;
                }
                // A non-blocking probe returned a live thread.
                return ETIMEDOUT;
            }
        }
    }
}

/// `SYS_THREAD_DETACH` (86): detach a thread so its slot is reaped when it
/// exits.  A join on a detached thread returns EINVAL and any joiner already
/// blocked on it is woken.
unsafe fn sys_thread_detach(tid: u32) -> i64 {
    let src = sched::current();
    if src.is_null() || (*src).user == 0 || (*src).abi != 0 {
        return EINVAL;
    }
    let tgid = (*src).tgid;
    match sched::detach_native_thread(tgid, tid) {
        Some((slot, zombie, waiter)) => {
            if waiter != 0 {
                sched::wake_task_slot(waiter);
            }
            if zombie {
                sched::reap(slot);
            }
            0
        }
        None => ESRCH,
    }
}

unsafe fn sys_brk(addr: u64) -> i64 {
    let t = mm_task();
    if t.is_null() {
        return EINVAL;
    }
    let old = (*t).brk;
    if addr == 0 {
        return old as i64;
    }
    if addr < (*t).brk_start {
        return EINVAL;
    }
    if addr > user::USER_HEAP_LIMIT {
        return ENOMEM;
    }
    if addr > old {
        let start = (old + 4095) & !4095;
        let end = (addr + 4095) & !4095;
        if end > start {
            if !crate::vmm::map_eager_range((*t).pml4, start, end - start, true, false) {
                return ENOMEM;
            }
        }
        (*t).brk = addr;
        return addr as i64;
    }
    if addr < old {
        let start = (addr + 4095) & !4095;
        let end = (old + 4095) & !4095;
        let mut p = start;
        while p < end {
            crate::vmm::release_user_page((*t).pml4, p);
            p += 4096;
        }
        (*t).brk = addr;
        return addr as i64;
    }
    old as i64
}

unsafe fn sys_uname(ptr: u64, len: usize) -> i64 {
    let text = b"FerrumOS 0.1.3 x86_64\n";
    let n = len.min(text.len());
    let pml4 = (*sched::current()).pml4;
    if user::copy_to_user(pml4, ptr, &text[..n]).is_err() {
        return EFAULT;
    }
    n as i64
}

unsafe fn sys_spawn(path_ptr: u64, path_len: usize, stdout_fd: i32) -> i64 {    let pml4 = (*sched::current()).pml4;
    let pathbuf = match user::read_user_path(pml4, path_ptr, path_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let path = match core::str::from_utf8(&pathbuf[..path_len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    let parent = sched::current_tgid();
    let pid = match user::spawn(path, &[], parent) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    unsafe {
        let parent_task = sched::current();
        if let Some(child) = sched::task_mut(pid) {
            // POSIX-style cwd inheritance: a spawned native child starts in
            // the directory its parent is in, so a shell can `cd /disk` and
            // run `cat hello.txt` as a new process.  `create_user` leaves
            // both fields zero, which `vfs` reads as `/`.
            if !parent_task.is_null() {
                (*child).cwd = (*parent_task).cwd;
                (*child).cwd_gen = (*parent_task).cwd_gen;
            }
            // POSIX-style inheritance: non-CLOEXEC descriptors are copied into
            // a fresh table, then the explicit stdout redirection (a FerrumOS
            // native extension) overrides fd 1 and 2.
            sched::inherit_fd_table(parent_task, child);
        }
        if stdout_fd >= 0 {
            let parent_table = sched::peek_fdtable(parent_task);
            let open = sched::fdtable::acquire(parent_table, stdout_fd);
            if !open.is_null() && (*open).kind == crate::pipe::FD_PIPE_WRITE {
                if let Some(child) = sched::task_mut(pid) {
                    let child_table = sched::task_fdtable(child);
                    if child_table.is_null() {
                        sched::fdtable::open_put(open);
                    } else if sched::fdtable::install(child_table, 1, open, 0).is_err() {
                        sched::fdtable::open_put(open);
                    } else {
                        sched::fdtable::open_ref(open);
                        if sched::fdtable::install(child_table, 2, open, 0).is_err() {
                            sched::fdtable::open_put(open);
                        }
                    }
                } else {
                    sched::fdtable::open_put(open);
                }
            } else if !open.is_null() {
                sched::fdtable::open_put(open);
            }
        }
    }
    pid as i64
}

/// Read a small `repr(C)` request value from user memory.  `read_user`
/// validates every page, so an unmapped or kernel pointer returns EFAULT.
unsafe fn read_user_value<T: Copy>(pml4: u64, ptr: u64) -> Result<T, i32> {
    if ptr == 0 {
        return Err(EFAULT as i32);
    }
    let mut value = MaybeUninit::<T>::uninit();
    let bytes = core::slice::from_raw_parts_mut(
        value.as_mut_ptr() as *mut u8,
        core::mem::size_of::<T>(),
    );
    user::read_user(pml4, ptr, bytes)?;
    Ok(value.assume_init())
}

/// Read an `ExecString[]` vector.  Bounds are enforced before allocation:
/// at most 64 strings and at most 4096 bytes per string.
unsafe fn read_exec_strings(
    pml4: u64,
    ptr: u64,
    count: u64,
) -> Result<alloc::vec::Vec<alloc::vec::Vec<u8>>, i32> {
    if count > user::EXEC_MAX_STRINGS as u64 {
        return Err(EINVAL as i32);
    }
    let n = count as usize;
    let mut out: alloc::vec::Vec<alloc::vec::Vec<u8>> = alloc::vec::Vec::new();
    if out.try_reserve_exact(n).is_err() {
        return Err(ENOMEM as i32);
    }
    if n == 0 {
        return Ok(out);
    }
    if ptr == 0 {
        return Err(EFAULT as i32);
    }
    for i in 0..n {
        let elem = ptr
            .checked_add((i * core::mem::size_of::<ExecString>()) as u64)
            .ok_or(EFAULT as i32)?;
        let es: ExecString = read_user_value(pml4, elem)?;
        if es.len > user::EXEC_MAX_STRING_LEN as u64 {
            return Err(EINVAL as i32);
        }
        let len = es.len as usize;
        let mut s: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
        if s.try_reserve_exact(len).is_err() {
            return Err(ENOMEM as i32);
        }
        s.resize(len, 0);
        if len != 0 {
            user::read_user(pml4, es.ptr, &mut s)?;
        }
        out.push(s);
    }
    Ok(out)
}

/// One argv/envp string for the shell `SYS_SPAWN_EX` request.
#[repr(C)]
#[derive(Clone, Copy)]
struct SpawnString {
    ptr: u64,
    len: u64,
}

/// `SpawnReq.flags` bit 0: install only the requested stdio descriptors (plus
/// the caller's 0/1/2 for unrequested slots) instead of inheriting the whole
/// descriptor table.  Required by pipe-based helpers: inheriting both ends of
/// the stdin pipe keeps a writer alive forever, so the child never sees EOF.
const SPAWN_FLAG_EXPLICIT_STDIO: u32 = 1;

/// `SYS_SPAWN_EX` request (54/55 shell ABI).
#[repr(C)]
#[derive(Clone, Copy)]
struct SpawnReq {
    path_ptr: u64,
    path_len: u64,
    argv_ptr: u64,
    argc: u64,
    envp_ptr: u64,
    envc: u64,
    stdin_fd: i32,
    stdout_fd: i32,
    stderr_fd: i32,
    flags: u32,
}

/// Install one of the caller's descriptors as a child standard descriptor
/// for an explicit-stdio spawn.  Unlike [`install_child_std`] the child has no
/// inherited copy, so the source is read from the parent's table.
unsafe fn install_parent_std(pid: u32, src_fd: i32, dst_fd: i32) -> Result<(), i64> {
    if src_fd < 0 {
        return Ok(());
    }
    let child = match sched::task_mut(pid) {
        Some(c) => c,
        None => return Err(ENOENT),
    };
    let ct = sched::task_fdtable(child);
    if ct.is_null() {
        return Err(ENOMEM);
    }
    let pt = sched::task_fdtable(sched::current());
    let open = sched::fdtable::acquire(pt, src_fd);
    if open.is_null() {
        return Err(EBADF);
    }
    match sched::fdtable::install(ct, dst_fd, open, 0) {
        Ok(()) => Ok(()),
        Err(e) => {
            // `install` returns the reference to the caller on failure.
            sched::fdtable::open_put(open);
            Err(fd_err(e))
        }
    }
}

/// Map a caller descriptor into a child standard descriptor.  The child has
/// already inherited the caller's table, so this is a `dup2` inside the child
/// and does not mutate the parent.
unsafe fn install_child_std(pid: u32, src_fd: i32, dst_fd: i32) -> Result<(), i64> {
    if src_fd < 0 {
        return Ok(());
    }
    let child = match sched::task_mut(pid) {
        Some(c) => c,
        None => return Err(ENOENT),
    };
    let table = sched::task_fdtable(child);
    if table.is_null() {
        return Err(ENOMEM);
    }
    match sched::fdtable::dup_to(table, src_fd, dst_fd, false, false) {
        Ok(_) => Ok(()),
        Err(e) => Err(fd_err(e)),
    }
}

unsafe fn read_spawn_strings(
    pml4: u64, ptr: u64, count: u64,
) -> Result<alloc::vec::Vec<alloc::vec::Vec<u8>>, i64> {
    if count > 64 {
        return Err(EINVAL);
    }
    if count == 0 {
        return Ok(alloc::vec::Vec::new());
    }
    if ptr == 0 {
        return Err(EFAULT);
    }
    let mut out = alloc::vec::Vec::new();
    if out.try_reserve_exact(count as usize).is_err() {
        return Err(ENOMEM);
    }
    for i in 0..count {
        let mut raw = [0u8; 16];
        if user::read_user(pml4, ptr + i * 16, &mut raw).is_err() {
            return Err(EFAULT);
        }
        let sp = SpawnString {
            ptr: u64::from_le_bytes(raw[0..8].try_into().unwrap()),
            len: u64::from_le_bytes(raw[8..16].try_into().unwrap()),
        };
        if sp.len > 4096 {
            return Err(EINVAL);
        }
        let mut buf = alloc::vec::Vec::new();
        if buf.try_reserve_exact(sp.len as usize).is_err() {
            return Err(ENOMEM);
        }
        buf.resize(sp.len as usize, 0);
        if sp.len != 0 && user::read_user(pml4, sp.ptr, &mut buf).is_err() {
            return Err(EFAULT);
        }
        out.push(buf);
    }
    Ok(out)
}

/// `SYS_SPAWN_EX`: spawn with argv, envp and explicit child stdio.
unsafe fn sys_spawn_ex(req_ptr: u64) -> i64 {
    if req_ptr == 0 {
        return EFAULT;
    }
    let pml4 = (*sched::current()).pml4;
    let mut raw = [0u8; core::mem::size_of::<SpawnReq>()];
    if user::read_user(pml4, req_ptr, &mut raw).is_err() {
        return EFAULT;
    }
    let req: SpawnReq = core::ptr::read_unaligned(raw.as_ptr() as *const SpawnReq);
    if req.flags & !SPAWN_FLAG_EXPLICIT_STDIO != 0 {
        return EINVAL;
    }
    let pathbuf = match user::read_user_path(pml4, req.path_ptr, req.path_len as usize) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let path = match core::str::from_utf8(&pathbuf[..req.path_len as usize]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    let argv_raw = match read_spawn_strings(pml4, req.argv_ptr, req.argc) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let envp_raw = match read_spawn_strings(pml4, req.envp_ptr, req.envc) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let av = match string_refs(&argv_raw) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let ev = match string_refs(&envp_raw) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let parent = sched::current_tgid();
    let explicit_stdio = req.flags & SPAWN_FLAG_EXPLICIT_STDIO != 0;
    // Create the child and install its stdio as one non-preemptible step.
    // `create_user` enqueues a READY task immediately; without this gate the
    // child can run before `install_child_std` and see the parent's serial
    // descriptors instead of the PTY (observed as a silent `sh -i` terminal).
    // Native ring-3 tasks are BSP-pinned, so disabling interrupts on the BSP
    // is sufficient to keep the child from being scheduled here.
    let ints = crate::cpu::interrupts_enabled();
    if ints {
        crate::cpu::cli();
    }
    let pid = match user::spawn_env(path, &av, &ev, parent) {
        Ok(p) => p,
        Err(e) => {
            if ints {
                crate::cpu::sti();
            }
            return e as i64;
        }
    };
    {
        let parent_task = sched::current();
        if let Some(child) = sched::task_mut(pid) {
            if explicit_stdio {
                // Explicit-stdio spawn: do not inherit the caller's whole
                // descriptor table.  A pipe child that keeps a copy of the
                // write end can never observe EOF (the PolicyKit helper read
                // its password and then blocked forever).  Start from the
                // default console trio, then copy the caller's own 0/1/2 so
                // a -1 slot keeps its documented "inherit" meaning.
                match sched::fdtable::create() {
                    Some(t) => (*child).fdtable = t,
                    None => {
                        if ints {
                            crate::cpu::sti();
                        }
                        sched::kill(pid, 125);
                        return ENOMEM;
                    }
                }
            } else {
                sched::inherit_fd_table(parent_task, child);
            }
            // A spawned child inherits the parent's working directory.
            if !parent_task.is_null() {
                (*child).cwd = (*parent_task).cwd;
                (*child).cwd_gen = (*parent_task).cwd_gen;
            }
        }
    }
    for (src, dst) in [
        (req.stdin_fd, 0i32),
        (req.stdout_fd, 1),
        (req.stderr_fd, 2),
    ] {
        if src >= 0 {
            let r = if explicit_stdio {
                install_parent_std(pid, src, dst)
            } else {
                install_child_std(pid, src, dst)
            };
            if let Err(e) = r {
                if ints {
                    crate::cpu::sti();
                }
                sched::kill(pid, 125);
                return e;
            }
        }
    }
    if explicit_stdio {
        // Fill unrequested stdio slots from the caller's corresponding fds.
        for dst in 0..3i32 {
            let requested = match dst {
                0 => req.stdin_fd,
                1 => req.stdout_fd,
                _ => req.stderr_fd,
            };
            if requested < 0 {
                let _ = install_parent_std(pid, dst, dst);
            }
        }
    }
    if ints {
        crate::cpu::sti();
    }
    pid as i64
}

unsafe fn sys_dup(oldfd: i32) -> i64 {
    if oldfd < 0 {
        return EBADF;
    }
    let table = sched::task_fdtable(sched::current());
    if table.is_null() {
        return ENOMEM;
    }
    match sched::fdtable::dup_from(table, oldfd, sched::fdtable::FD_MIN_ALLOC, false) {
        Ok(fd) => fd as i64,
        Err(e) => fd_err(e),
    }
}

unsafe fn sys_dup2(oldfd: i32, newfd: i32) -> i64 {
    if oldfd < 0 || newfd < 0 {
        return EBADF;
    }
    let table = sched::task_fdtable(sched::current());
    if table.is_null() {
        return ENOMEM;
    }
    match sched::fdtable::dup_to(table, oldfd, newfd, false, false) {
        Ok(fd) => {
            if oldfd != newfd {
                // `dup2` replaces the target descriptor, so a registration
                // that named it is stale (the same rule as `close`).
                native_pollset_invalidate((*sched::current()).pml4, newfd);
            }
            fd as i64
        }
        Err(e) => fd_err(e),
    }
}

fn string_refs(
    strings: &[alloc::vec::Vec<u8>],
) -> Result<alloc::vec::Vec<&[u8]>, i32> {
    let mut out: alloc::vec::Vec<&[u8]> = alloc::vec::Vec::new();
    if out.try_reserve_exact(strings.len()).is_err() {
        return Err(ENOMEM as i32);
    }
    for s in strings {
        out.push(s.as_slice());
    }
    Ok(out)
}

/// Copy a bounded native path from user memory.  Paths use the same
/// `user::PATH_BUF` ceiling as `SYS_OPEN`; NUL bytes and invalid UTF-8 are
/// rejected.  The ceiling is the VFS path limit, not the old 128-byte one,
/// because a single legal component is 255 bytes.
unsafe fn read_exec_path(pml4: u64, ptr: u64, len: u64) -> Result<alloc::vec::Vec<u8>, i32> {
    if len == 0 || len >= user::PATH_BUF as u64 {
        return Err(EINVAL as i32);
    }
    let mut path: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    if path.try_reserve_exact(len as usize).is_err() {
        return Err(ENOMEM as i32);
    }
    path.resize(len as usize, 0);
    user::read_user(pml4, ptr, &mut path)?;
    if path.contains(&0) {
        return Err(EINVAL as i32);
    }
    Ok(path)
}

/// `SYS_EXEC` (56): replace the calling native task's image in place.
///
/// `frame` is the caller's `NativeRegs`; on success only its saved user
/// RIP/RSP/RFLAGS are rewritten, so the `iretq`/`sysretq` return enters the
/// new image.  Every validation and the address-space swap happen inside
/// `user::exec_current`, which is failure-atomic: a failed exec leaves the
/// caller's frame untouched.
unsafe fn sys_exec(req_ptr: u64, frame: *mut NativeRegs) -> i64 {
    if frame.is_null() {
        // The legacy interrupt_dispatch path has no saved user frame to
        // rewrite; native user code always reaches exec through syscall/int80.
        return EINVAL;
    }
    // exec replaces the whole address space, including pages other native
    // threads are running on.  Reject a live thread group instead of freeing
    // a PML4 that a sibling still uses.
    let cur = sched::current();
    if cur.is_null() || (*cur).thread != 0 || sched::group_has_threads((*cur).tgid) {
        return EINVAL;
    }
    let pml4 = (*sched::current()).pml4;
    let req: ExecReq = match read_user_value(pml4, req_ptr) {
        Ok(r) => r,
        Err(e) => return e as i64,
    };
    if req.flags != 0 {
        return EINVAL;
    }
    if req.argc > user::EXEC_MAX_STRINGS as u64 || req.envc > user::EXEC_MAX_STRINGS as u64 {
        return EINVAL;
    }
    let path_buf = match read_exec_path(pml4, req.path_ptr, req.path_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let path = match core::str::from_utf8(&path_buf) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    let argv = match read_exec_strings(pml4, req.argv_ptr, req.argc) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let envp = match read_exec_strings(pml4, req.envp_ptr, req.envc) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let av = match string_refs(&argv) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let ev = match string_refs(&envp) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    match user::exec_current(path, &av, &ev) {
        Ok((entry, rsp)) => {
            // The return instruction (iretq or sysretq) consumes this frame,
            // so no scheduler round trip is involved.  Failures above never
            // touch the caller's saved context.
            let f = &mut *frame;
            f.user_rip = entry;
            f.user_rsp = rsp;
            f.rflags = 0x202;
            0
        }
        Err(e) => e as i64,
    }
}

/// `SYS_SPAWN_LINUX` (57): create a Linux-ABI child from a native parent.
unsafe fn sys_spawn_linux(req_ptr: u64) -> i64 {
    let pml4 = (*sched::current()).pml4;
    let req: SpawnLinuxReq = match read_user_value(pml4, req_ptr) {
        Ok(r) => r,
        Err(e) => return e as i64,
    };
    if req.flags != 0 {
        return EINVAL;
    }
    if req.stdin_fd < -1 || req.stdout_fd < -1 || req.stderr_fd < -1 {
        return EINVAL;
    }
    if req.argc > user::EXEC_MAX_STRINGS as u64 || req.envc > user::EXEC_MAX_STRINGS as u64 {
        return EINVAL;
    }
    let path_buf = match read_exec_path(pml4, req.path_ptr, req.path_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let path = match core::str::from_utf8(&path_buf) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    let argv = match read_exec_strings(pml4, req.argv_ptr, req.argc) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let envp = match read_exec_strings(pml4, req.envp_ptr, req.envc) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let av = match string_refs(&argv) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let ev = match string_refs(&envp) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let file = match crate::linux::read_vfs_file(path) {
        Ok(f) => f,
        Err(e) => return e as i64,
    };
    let io = [req.stdin_fd, req.stdout_fd, req.stderr_fd];
    match crate::linux::spawn_ex_io(&file, path, &av, &ev, sched::current_pid(), &io) {
        Ok(pid) => pid as i64,
        Err(e) => e as i64,
    }
}

unsafe fn sys_readdir(path_ptr: u64, path_len: usize, buf: u64, max: usize) -> i64 {
    let pml4 = (*sched::current()).pml4;
    let pathbuf = match user::read_user_path(pml4, path_ptr, path_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let path = match core::str::from_utf8(&pathbuf[..path_len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    let dir = match vfs::lookup_result(path) {
        Ok(i) => i,
        // Keep the established NotFound -> -3 mapping (the native `stat`
        // ENOENT) but surface an over-long component as ENAMETOOLONG rather
        // than pretending the file does not exist.
        Err(crate::mount::Error::Access) => return -13,
        Err(crate::mount::Error::Perm) => return -1,
        Err(crate::mount::Error::NameTooLong) => return ENAMETOOLONG,
        Err(_) => return ENOENT,
    };
    if !vfs::is_dir(dir) {
        return EINVAL;
    }
    if let Err(e) = vfs::check_node_access(dir, vfs::MAY_READ) {
        return crate::mount::errno(e);
    }
    // `max` is an entry count plus an optional layout flag.  A v2 caller ORs
    // in `READDIR_V2` and gets 272-byte records with the full 255-byte name;
    // a v1 caller passes a plain count and gets the legacy 80-byte stride.
    let v2 = max & READDIR_V2 != 0;
    let max = (max & !READDIR_V2).min(NATIVE_READDIR_MAX);
    let stride = if v2 {
        core::mem::size_of::<Dirent>()
    } else {
        core::mem::size_of::<DirentV1>()
    };
    if let Some((mount_id, file_id)) = vfs::mount_dir(dir) {
        // List the mounted filesystem itself.  The VFS child list is a cache
        // populated lazily by lookup; a package transaction can create a
        // directory node before its entries exist, and then readdir of that
        // cached node would miss newly installed files.  `crate::mount::list` is
        // authoritative (and Fs2 serves it from the live writer overlay).
        let mut infos: alloc::vec::Vec<crate::mount::EntryInfo> = alloc::vec::Vec::new();
        let listed = crate::mount::list(
            mount_id,
            file_id,
            &mut |info: &crate::mount::EntryInfo| {
                if infos.len() < max {
                    infos.push(*info);
                }
            },
        );
        if let Err(e) = listed {
            return crate::mount::errno(e);
        }
        let mut entries: alloc::vec::Vec<Dirent> = alloc::vec::Vec::new();
        for info in infos {
            let name = info.name_bytes();
            if (v2 && name.len() >= vfs::NAME_MAX) || (!v2 && name.len() >= 64) {
                return ENAMETOOLONG;
            }
            let mut d = Dirent {
                name: [0; 256],
                kind: if info.is_dir { 1 } else { 0 },
                version: DIRENT_VERSION,
                _pad: [0; 2],
                node: vfs::ensure_child(dir, mount_id, &info).unwrap_or(0),
                size: info.size,
            };
            d.name[..name.len()].copy_from_slice(name);
            entries.push(d);
        }
        let mut done = 0usize;
        while done < entries.len() {
            let b = core::cmp::min(8, entries.len() - done);
            let Some(dst) = buf.checked_add((done * stride) as u64) else {
                return EFAULT;
            };
            if v2 {
                let bytes = core::slice::from_raw_parts(
                    entries[done..].as_ptr() as *const u8,
                    b * core::mem::size_of::<Dirent>(),
                );
                if user::copy_to_user(pml4, dst, bytes).is_err() {
                    return EFAULT;
                }
            } else {
                for (i, d) in entries[done..done + b].iter().enumerate() {
                    let nlen = d.name.iter().position(|&x| x == 0).unwrap_or(0);
                    let mut rec = DirentV1 {
                        name: [0; 64],
                        kind: d.kind,
                        version: DIRENT_V1_VERSION,
                        _pad: [0; 2],
                        node: d.node,
                        size: d.size,
                    };
                    rec.name[..nlen].copy_from_slice(&d.name[..nlen]);
                    let bytes = core::slice::from_raw_parts(
                        &rec as *const DirentV1 as *const u8,
                        core::mem::size_of::<DirentV1>(),
                    );
                    let Some(at) = dst.checked_add((i * stride) as u64) else {
                        return EFAULT;
                    };
                    if user::copy_to_user(pml4, at, bytes).is_err() {
                        return EFAULT;
                    }
                }
            }
            done += b;
        }
        return done as i64;
    }
    // The kernel serializes one bounded batch at a time, so the syscall frame
    // is a constant.  Arithmetic: the batch below is 8 × 272 = 2,176 bytes
    // for v2 and 8 × 80 = 640 bytes for v1, regardless of the caller's
    // window.  The window itself is the caller's array: a 4096-entry v2
    // window is 1,114,112 bytes (1.06 MiB) of user memory, which is why the
    // userland batches are much smaller and `find` lowers its recursive
    // per-frame batch (see user/programs/find.rs).
    const BATCH: usize = 8;
    let mut batch: [Dirent; BATCH] = [const {
        Dirent {
            name: [0; 256],
            kind: 0,
            version: DIRENT_VERSION,
            _pad: [0; 2],
            node: 0,
            size: 0,
        }
    }; BATCH];
    let mut n = 0usize;
    let mut cur = vfs::first_child(dir);
    // `node_used` is the width-agnostic end-of-list test: it is false for the
    // sentinel (`u16::MAX` today, `u32::MAX` after the node-table widen) and
    // for a slot that was unlinked mid-walk.
    while vfs::node_used(cur) && n < max {
        let mut b = 0usize;
        while vfs::node_used(cur) && n < max && b < BATCH {
            let name = vfs::node_name(cur);
            // A name that does not fit the record is an error, never a
            // truncated listing: that truncation is what made a long FFS2
            // name both unlistable and unopenable.  The v2 record fits the
            // full VFS/FFS2 limit, so only the legacy v1 stride can hit this.
            if v2 {
                if name.len() >= vfs::NAME_MAX {
                    return ENAMETOOLONG;
                }
            } else if name.len() >= 64 {
                return ENAMETOOLONG;
            }
            // The batch array is reused across copies, so each slot's name
            // must be cleared first: a shorter name after a longer one would
            // otherwise keep the longer name's tail and every caller that
            // reads `name` as a string would see a corrupted entry.
            batch[b].name = [0; 256];
            batch[b].name[..name.len()].copy_from_slice(name);
            batch[b].kind = if vfs::is_dir(cur) { 1 } else { 0 };
            batch[b].node = cur as u32;
            batch[b].size = vfs::size(cur);
            b += 1;
            cur = vfs::next_sibling(cur);
        }
        if b == 0 {
            break;
        }
        let Some(dst) = buf.checked_add((n * stride) as u64) else {
            return EFAULT;
        };
        if v2 {
            let bytes = core::slice::from_raw_parts(
                batch.as_ptr() as *const u8,
                b * core::mem::size_of::<Dirent>(),
            );
            if user::copy_to_user(pml4, dst, bytes).is_err() {
                return EFAULT;
            }
        } else {
            for (i, d) in batch[..b].iter().enumerate() {
                // `name` was already length-checked to fit 63 bytes above.
                let nlen = d.name.iter().position(|&x| x == 0).unwrap_or(0);
                let mut rec = DirentV1 {
                    name: [0; 64],
                    kind: d.kind,
                    version: DIRENT_V1_VERSION,
                    _pad: [0; 2],
                    node: d.node,
                    size: d.size,
                };
                rec.name[..nlen].copy_from_slice(&d.name[..nlen]);
                let bytes = core::slice::from_raw_parts(
                    &rec as *const DirentV1 as *const u8,
                    core::mem::size_of::<DirentV1>(),
                );
                let Some(at) = dst.checked_add((i * stride) as u64) else {
                    return EFAULT;
                };
                if user::copy_to_user(pml4, at, bytes).is_err() {
                    return EFAULT;
                }
            }
        }
        n += b;
    }
    n as i64
}

unsafe fn sys_stat(path_ptr: u64, path_len: usize, out: u64) -> i64 {
    let pml4 = (*sched::current()).pml4;
    let pathbuf = match user::read_user_path(pml4, path_ptr, path_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let path = match core::str::from_utf8(&pathbuf[..path_len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    let idx = match vfs::lookup_result(path) {
        Ok(i) => i,
        Err(crate::mount::Error::Access) => return -13,
        Err(crate::mount::Error::Perm) => return -1,
        Err(crate::mount::Error::NameTooLong) => return ENAMETOOLONG,
        Err(_) => return ENOENT,
    };
    let st = Stat {
        size: vfs::size(idx) as u64,
        kind: if vfs::is_dir(idx) { 1 } else { 0 },
        _pad: 0,
    };
    if copy_struct(out, &st).is_err() {
        return EFAULT;
    }
    0
}

/// Native extended metadata (`SYS_STAT_META`, 105).  The caller passes a
/// versioned output struct; the kernel validates its header before filling it
/// from the VFS `StatInfo`.  Mode includes the file-type bits, as in POSIX.
///
/// `kind` is the documented 0 file / 1 directory / 2 symlink / 3 other split:
/// "other" is any non-regular, non-directory, non-symlink node (character and
/// block devices, FIFOs, sockets).  The pre-widen code only recognised block
/// devices as 3 and reported a character device as a regular file, which
/// contradicted the documented meaning; the classification now follows the
/// POSIX type bits for every type.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FsMeta {
    pub version: u32,
    pub total_size: u32,
    pub ino: u64,
    pub size: u64,
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub blocks: u32,
    pub kind: u32,
    pub flags: u32,
}
const _: () = assert!(core::mem::size_of::<FsMeta>() == 80);
const STAT_META_VERSION: u32 = 1;
/// `FsMeta.flags` request bit: classify the path's final component itself
/// instead of following a trailing symlink (`lstat` semantics).  A v1 caller
/// that leaves `flags` zero keeps the historical follow behaviour, and a
/// pre-widen kernel rejects the whole request with `EINVAL` rather than
/// silently following, so the two are never confused.
const STAT_META_NOFOLLOW: u32 = 1;

unsafe fn sys_stat_meta(path_ptr: u64, path_len: usize, out: u64) -> i64 {
    let req: FsMeta = match read_user_struct(out) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if req.version != STAT_META_VERSION
        || req.total_size != core::mem::size_of::<FsMeta>() as u32
        || req.flags & !STAT_META_NOFOLLOW != 0
    {
        return EINVAL;
    }
    let pml4 = (*sched::current()).pml4;
    let pathbuf = match user::read_user_path(pml4, path_ptr, path_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let path = match core::str::from_utf8(&pathbuf[..path_len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    let idx = match if req.flags & STAT_META_NOFOLLOW != 0 {
        vfs::lookup_nofollow_result(path)
    } else {
        vfs::lookup_result(path)
    } {
        Ok(i) => i,
        Err(crate::mount::Error::Access) => return -13,
        Err(crate::mount::Error::Perm) => return -1,
        Err(crate::mount::Error::NameTooLong) => return ENAMETOOLONG,
        Err(_) => return ENOENT,
    };
    let Some(st) = vfs::stat_info(idx) else {
        return ENOENT;
    };
    // `kind` follows the POSIX file-type bits, then `is_dir`/`is_symlink` as a
    // fallback for a backing store that reports a bare mode.  A character or
    // block device is "other" (3), not a regular file: the old code tested
    // only `0o060000`, so `/dev/null` (0o020666) came back as a file.
    let kind = if st.is_dir || st.mode & 0o170000 == 0o040000 {
        1
    } else if st.is_symlink() || st.mode & 0o170000 == 0o120000 {
        2
    } else if st.mode & 0o170000 == 0o100000 || st.mode & 0o170000 == 0 {
        // A regular file, or a backing store with no type bits at all (the
        // memfs/initrd fallback reports only permission bits).
        0
    } else {
        // Character device, block device, FIFO or socket.
        3
    };
    let meta = FsMeta {
        version: STAT_META_VERSION,
        total_size: core::mem::size_of::<FsMeta>() as u32,
        ino: st.id,
        size: st.size,
        atime: st.atime,
        mtime: st.mtime,
        ctime: st.ctime,
        mode: st.mode as u32,
        uid: st.uid,
        gid: st.gid,
        nlink: st.nlink.max(1),
        blocks: st.blocks,
        kind,
        flags: 0,
    };
    if copy_struct(out, &meta).is_err() {
        return EFAULT;
    }
    0
}

/// Native `chdir` (`SYS_CHDIR`, 106): `chdir(path_ptr, path_len)`.
///
/// Records the resolved directory node and its generation on the calling
/// task, exactly like the Linux `sys_chdir`.  The generation is what keeps a
/// recycled node slot from aliasing a stale cwd after the directory is
/// removed.  Relative operands resolve against the current cwd, so
/// `chdir("..")` means what a user expects.  Children inherit both fields
/// (`sched::create_native_fork`), which is why no per-fork fixup is needed.
unsafe fn sys_chdir(path_ptr: u64, path_len: usize) -> i64 {
    let pml4 = (*sched::current()).pml4;
    let pathbuf = match user::read_user_path(pml4, path_ptr, path_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let path = match core::str::from_utf8(&pathbuf[..path_len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    let idx = match vfs::lookup_result(path) {
        Ok(i) => i,
        Err(e) => return crate::mount::errno(e),
    };
    if !vfs::is_dir(idx) {
        // POSIX reports ENOTDIR for a non-directory target; the Linux layer
        // maps the same case to ENOTDIR.
        return ENOTDIR;
    }
    let gen = vfs::node_generation(idx).unwrap_or(0);
    let t = sched::current();
    if t.is_null() {
        return EINVAL;
    }
    (*t).cwd = idx;
    (*t).cwd_gen = gen;
    0
}

/// Native `getcwd` (`SYS_GETCWD`, 107): `getcwd(buf_ptr, buf_len)`.
///
/// Writes the canonical absolute path of the calling task's cwd and returns
/// the byte count (no NUL, matching `SYS_READLINK` and the native string
/// convention).  A task with no cwd reports `/`.  `buf_len` must hold the
/// whole path plus a NUL terminator for callers that treat the result as a C
/// string: the NUL is written but not counted in the return value, and a
/// short buffer fails with ERANGE (-34) rather than returning a truncated
/// path.
unsafe fn sys_getcwd(buf_ptr: u64, buf_len: usize) -> i64 {
    let t = sched::current();
    if t.is_null() {
        return EINVAL;
    }
    let mut path = [0u8; vfs::PATH_MAX];
    let idx = (*t).cwd;
    let n = if idx == 0 {
        path[0] = b'/';
        1
    } else {
        if !vfs::node_used(idx) || vfs::node_generation(idx) != Some((*t).cwd_gen) {
            return ENOENT;
        }
        let n = vfs::path_string(idx, &mut path);
        if n == 0 {
            path[0] = b'/';
            1
        } else {
            n
        }
    };
    if buf_len < n + 1 {
        return ERANGE;
    }
    path[n] = 0;
    let pml4 = (*t).pml4;
    if user::copy_to_user(pml4, buf_ptr, &path[..n + 1]).is_err() {
        return EFAULT;
    }
    n as i64
}

/// Copy one fixed-size native ABI struct out of user memory.
unsafe fn read_user_struct<T: Copy>(ptr: u64) -> Result<T, i64> {    if ptr == 0 {
        return Err(EFAULT);
    }
    let pml4 = (*sched::current()).pml4;
    let mut v = MaybeUninit::<T>::uninit();
    let bytes =
        core::slice::from_raw_parts_mut(v.as_mut_ptr() as *mut u8, core::mem::size_of::<T>());
    if user::read_user(pml4, ptr, bytes).is_err() {
        return Err(EFAULT);
    }
    Ok(v.assume_init())
}

/// `SYS_CRED` (98).  Native-table only; the Linux ABI has no equivalent
/// number and cannot see these handles.
unsafe fn sys_cred(op: u64, ptr: u64, arg: u64, extra: u64, auth: u64) -> i64 {
    use crate::authority::{NativeAuthorityV1, AUTHORITY_SLOTS};
    use crate::cred::{NativeCredV1, NATIVE_CRED_SIZE, NATIVE_CRED_VERSION};
    match op {
        CRED_GET => match crate::cred::native_get() {
            Ok(out) => {
                if copy_struct(ptr, &out).is_err() {
                    EFAULT
                } else {
                    0
                }
            }
            Err(e) => e as i64,
        },
        CRED_SET => {
            let req: NativeCredV1 = match read_user_struct(ptr) {
                Ok(v) => v,
                Err(e) => return e,
            };
            if req.version != NATIVE_CRED_VERSION || req.size != NATIVE_CRED_SIZE {
                return EINVAL;
            }
            match crate::cred::native_set(&req, auth as u32) {
                Ok(()) => 0,
                Err(e) => e as i64,
            }
        }
        CRED_DERIVE => {
            let mut req: NativeAuthorityV1 = match read_user_struct(ptr) {
                Ok(v) => v,
                Err(e) => return e,
            };
            if req.version != crate::authority::NATIVE_AUTHORITY_VERSION
                || req.size != crate::authority::NATIVE_AUTHORITY_SIZE
            {
                return EINVAL;
            }
            match crate::cred::native_derive(&mut req) {
                Ok(handle) => {
                    if copy_struct(ptr, &req).is_err() {
                        EFAULT
                    } else {
                        handle as i64
                    }
                }
                Err(e) => e as i64,
            }
        }
        CRED_REVOKE => match crate::cred::native_revoke(extra as u32, arg as u32) {
            Ok(n) => n as i64,
            Err(e) => e as i64,
        },
        CRED_LIST => {
            let mut list = [NativeAuthorityV1::zeroed(); AUTHORITY_SLOTS];
            let cap = (arg as usize).min(AUTHORITY_SLOTS);
            match crate::cred::native_list(&mut list[..cap]) {
                Ok(n) => {
                    if n == 0 {
                        return 0;
                    }
                    let pml4 = (*sched::current()).pml4;
                    let bytes = core::slice::from_raw_parts(
                        list.as_ptr() as *const u8,
                        n * core::mem::size_of::<NativeAuthorityV1>(),
                    );
                    if user::copy_to_user(pml4, ptr, bytes).is_err() {
                        EFAULT
                    } else {
                        n as i64
                    }
                }
                Err(e) => e as i64,
            }
        }
        _ => EINVAL,
    }
}

/// `SYS_SESSION` (99).
unsafe fn sys_session(op: u64, ptr: u64, _arg: u64, _extra: u64, auth: u64) -> i64 {
    use crate::session::{
        NativeSessionV1, NATIVE_SESSION_SIZE, NATIVE_SESSION_VERSION,
    };
    match op {
        SESSION_JOIN => {
            let mut req: NativeSessionV1 = match read_user_struct(ptr) {
                Ok(v) => v,
                Err(e) => return e,
            };
            if req.version != NATIVE_SESSION_VERSION || req.size != NATIVE_SESSION_SIZE {
                return EINVAL;
            }
            match crate::cred::native_session_join(&mut req, auth as u32) {
                Ok(()) => {
                    if copy_struct(ptr, &req).is_err() {
                        EFAULT
                    } else {
                        0
                    }
                }
                Err(e) => e as i64,
            }
        }
        SESSION_LEAVE => match crate::cred::native_session_leave() {
            Ok(()) => 0,
            Err(e) => e as i64,
        },
        SESSION_GET => {
            let mut out = NativeSessionV1::zeroed();
            match crate::cred::native_session_get(&mut out) {
                Ok(()) => {
                    if copy_struct(ptr, &out).is_err() {
                        EFAULT
                    } else {
                        0
                    }
                }
                Err(e) => e as i64,
            }
        }
        _ => EINVAL,
    }
}

/// `SYS_AUDIT` (100).
unsafe fn sys_audit(op: u64, ptr: u64, arg: u64, extra: u64, auth: u64) -> i64 {
    use crate::audit::{
        NativeAuditEventV1, AUDIT_EVENTS, NATIVE_AUDIT_SIZE, NATIVE_AUDIT_VERSION,
    };
    match op {
        AUDIT_APPEND => {
            let mut ev: NativeAuditEventV1 = match read_user_struct(ptr) {
                Ok(v) => v,
                Err(e) => return e,
            };
            if ev.version != NATIVE_AUDIT_VERSION || ev.size != NATIVE_AUDIT_SIZE {
                return EINVAL;
            }
            match crate::cred::native_audit_append(&mut ev, auth as u32) {
                Ok(seq) => {
                    if copy_struct(ptr, &ev).is_err() {
                        EFAULT
                    } else {
                        seq as i64
                    }
                }
                Err(e) => e as i64,
            }
        }
        AUDIT_READ => {
            let cap = (arg as usize).min(AUDIT_EVENTS);
            let mut out = [NativeAuditEventV1::zeroed(); AUDIT_EVENTS];
            match crate::cred::native_audit_read(&mut out[..cap], extra, auth as u32) {
                Ok(n) => {
                    if n == 0 {
                        return 0;
                    }
                    let pml4 = (*sched::current()).pml4;
                    let bytes = core::slice::from_raw_parts(
                        out.as_ptr() as *const u8,
                        n * core::mem::size_of::<NativeAuditEventV1>(),
                    );
                    if user::copy_to_user(pml4, ptr, bytes).is_err() {
                        EFAULT
                    } else {
                        n as i64
                    }
                }
                Err(e) => e as i64,
            }
        }
        _ => EINVAL,
    }
}

/// `SYS_PEERCRED` (101): fixed 64-byte native AF_UNIX peer identity.
/// `pid/uid/gid` come from the endpoint table's creator/peer snapshot; the
/// audit/principal fields are present only when that peer process attached a
/// ProcessCred, and `PEER_FLAG_PRINCIPAL` says which.  Nothing is fabricated:
/// a valid socket whose peer has no principal returns the real POSIX ids with
/// flags 0.
#[repr(C)]
#[derive(Clone, Copy)]
struct NativePeerCredV1 {
    version: u32,
    size: u32,
    pid: u32,
    uid: u32,
    gid: u32,
    flags: u32,
    audit_id: u64,
    principal_id: u32,
    reserved: u32,
    reserved2: [u64; 3],
}

const NATIVE_PEERCRED_VERSION: u32 = 1;
const NATIVE_PEERCRED_SIZE: u32 = 64;
const PEER_FLAG_PRINCIPAL: u32 = 1;

const _: () = assert!(
    core::mem::size_of::<NativePeerCredV1>() == NATIVE_PEERCRED_SIZE as usize
);

unsafe fn sys_peercred(fd: i32, ptr: u64, len: usize) -> i64 {
    let table = sched::peek_fdtable(sched::current());
    if table.is_null() {
        return EBADF;
    }
    let open = sched::fdtable::acquire(table, fd);
    if open.is_null() {
        return EBADF;
    }
    let kind = (*open).kind;
    let sock = (*open).pipe;
    sched::fdtable::open_put(open);
    if kind != crate::pipe::FD_UNIX {
        return EINVAL;
    }
    if ptr == 0 || len < NATIVE_PEERCRED_SIZE as usize {
        return EINVAL;
    }
    let Some((pid, uid, gid)) = crate::unix_socket::peer_cred(sock) else {
        return ENOSYS;
    };
    let mut out = NativePeerCredV1 {
        version: NATIVE_PEERCRED_VERSION,
        size: NATIVE_PEERCRED_SIZE,
        pid,
        uid,
        gid,
        flags: 0,
        audit_id: 0,
        principal_id: 0,
        reserved: 0,
        reserved2: [0; 3],
    };
    if let Some((audit, principal)) = crate::cred::identity_for_pid(pid) {
        out.flags |= PEER_FLAG_PRINCIPAL;
        out.audit_id = audit;
        out.principal_id = principal;
    }
    if copy_struct(ptr, &out).is_err() {
        EFAULT
    } else {
        0
    }
}

unsafe fn sys_time(ptr: u64, len: usize) -> i64 {
    let mut buf = [0u8; 64];
    let n = crate::rtc::format(&mut buf);
    let n = n.min(len);
    let pml4 = (*sched::current()).pml4;
    if user::copy_to_user(pml4, ptr, &buf[..n]).is_err() {
        return EFAULT;
    }
    n as i64
}

unsafe fn sys_clock_gettime(clockid: u64, ts_ptr: u64) -> i64 {
    if ts_ptr == 0 {
        return EFAULT;
    }
    if clockid > 1 {
        return EINVAL;
    }
    // A native task has a v3 vDSO page; read the same anchor and TSC delta
    // that ring-3 code uses, so `SYS_CLOCK_GETTIME` and `clock_*_ns()` agree
    // and both have sub-millisecond resolution.  The raw PIT/RTC value is the
    // fallback for a task whose page is not published yet (or a kernel
    // caller), matching the pre-M2 behaviour.
    let ns = match user::vdso_clock_ns(clockid) {
        Some(ns) => ns,
        None => match clockid {
            0 => crate::rtc::unix_ms().saturating_mul(1_000_000),
            _ => crate::pit::uptime_ms().saturating_mul(1_000_000),
        },
    };
    let mut ts = [0u8; 16];
    ts[0..8].copy_from_slice(&((ns / 1_000_000_000) as i64).to_le_bytes());
    ts[8..16].copy_from_slice(&((ns % 1_000_000_000) as i64).to_le_bytes());
    let pml4 = (*sched::current()).pml4;
    if user::copy_to_user(pml4, ts_ptr, &ts).is_err() {
        return EFAULT;
    }
    0
}

/// Copy and validate one batch of native iovecs.
///
/// The whole array is walked `IOV_BATCH` descriptors at a time so the kernel
/// stack cost is a fixed 1 KiB (512 bytes of raw descriptors plus 512 bytes
/// decoded) even when the caller passes the full `NATIVE_IOV_MAX`.  A single
/// `[(u64, u64); 1024]` buffer would have been 16 KiB of the 64 KiB kernel
/// stack in a syscall frame.
unsafe fn parse_iov_batch(
    pml4: u64,
    iov_ptr: u64,
    first: usize,
    count: usize,
) -> Result<[(u64, u64); IOV_BATCH], i64> {
    let mut raw = [0u8; IOV_BATCH * 16];
    let bytes = count * 16;
    let off = match (first as u64).checked_mul(16) {
        Some(v) => v,
        None => return Err(EINVAL),
    };
    let va = match iov_ptr.checked_add(off) {
        Some(v) => v,
        None => return Err(EFAULT),
    };
    if user::read_user(pml4, va, &mut raw[..bytes]).is_err() {
        return Err(EFAULT);
    }
    let mut out = [(0u64, 0u64); IOV_BATCH];
    for (i, slot) in out.iter_mut().enumerate().take(count) {
        let base = u64::from_le_bytes(raw[i * 16..i * 16 + 8].try_into().unwrap());
        let len = u64::from_le_bytes(raw[i * 16 + 8..i * 16 + 16].try_into().unwrap());
        if len > NATIVE_IO_MAX as u64 {
            return Err(EINVAL);
        }
        if len != 0
            && (base < user::USER_BASE
                || base
                    .checked_add(len)
                    .map_or(true, |end| end > user::USER_LIMIT))
        {
            return Err(EFAULT);
        }
        *slot = (base, len);
    }
    Ok(out)
}

unsafe fn sys_writev(fd: i32, iov_ptr: u64, count: usize) -> i64 {
    if count == 0 {
        return 0;
    }
    if count > NATIVE_IOV_MAX || iov_ptr == 0 {
        return EINVAL;
    }
    let pml4 = (*sched::current()).pml4;
    let table = sched::peek_fdtable(sched::current());
    let open = sched::fdtable::acquire(table, fd);
    let mut total = 0i64;
    if open.is_null() {
        // Preserve `sys_write`'s implicit console for a null table.
        if !(table.is_null() && (fd == 1 || fd == 2)) {
            return EBADF;
        }
        let mut first = 0usize;
        while first < count {
            let n = (count - first).min(IOV_BATCH);
            let iovs = match parse_iov_batch(pml4, iov_ptr, first, n) {
                Ok(v) => v,
                Err(e) => return if total > 0 { total } else { e },
            };
            for &(base, len) in &iovs[..n] {
                let mut done = 0u64;
                while done < len {
                    let w = console_write(pml4, base + done, (len - done) as usize);
                    if w < 0 {
                        return if total > 0 { total } else { w };
                    }
                    if w == 0 {
                        break;
                    }
                    done += w as u64;
                    total += w;
                }
            }
            first += n;
        }
        return total;
    }
    let mut first = 0usize;
    while first < count {
        let n = (count - first).min(IOV_BATCH);
        let iovs = match parse_iov_batch(pml4, iov_ptr, first, n) {
            Ok(v) => v,
            Err(e) => {
                sched::fdtable::open_put(open);
                return if total > 0 { total } else { e };
            }
        };
        for &(base, len) in &iovs[..n] {
            let mut done = 0u64;
            while done < len {
                let w = write_open(open, pml4, base + done, (len - done) as usize);
                if w < 0 {
                    sched::fdtable::open_put(open);
                    return if total > 0 { total } else { w };
                }
                if w == 0 {
                    break;
                }
                done += w as u64;
                total += w;
            }
        }
        first += n;
    }
    sched::fdtable::open_put(open);
    total
}

unsafe fn sys_readv(fd: i32, iov_ptr: u64, count: usize) -> i64 {
    if count == 0 {
        return 0;
    }
    if count > NATIVE_IOV_MAX || iov_ptr == 0 {
        return EINVAL;
    }
    let pml4 = (*sched::current()).pml4;
    let table = sched::peek_fdtable(sched::current());
    let open = sched::fdtable::acquire(table, fd);
    if open.is_null() {
        if !(table.is_null() && fd == 0) {
            return EBADF;
        }
        let mut total = 0i64;
        let mut first = 0usize;
        while first < count {
            let n = (count - first).min(IOV_BATCH);
            let iovs = match parse_iov_batch(pml4, iov_ptr, first, n) {
                Ok(v) => v,
                Err(e) => return if total > 0 { total } else { e },
            };
            for &(base, len) in &iovs[..n] {
                if len == 0 {
                    continue;
                }
                let got = console_read(pml4, base, len as usize);
                if got < 0 {
                    return if total > 0 { total } else { got };
                }
                total += got;
                if (got as u64) < len {
                    return total;
                }
            }
            first += n;
        }
        return total;
    }
    let mut total = 0i64;
    let mut first = 0usize;
    while first < count {
        let n = (count - first).min(IOV_BATCH);
        let iovs = match parse_iov_batch(pml4, iov_ptr, first, n) {
            Ok(v) => v,
            Err(e) => {
                sched::fdtable::open_put(open);
                return if total > 0 { total } else { e };
            }
        };
        for &(base, len) in &iovs[..n] {
            if len == 0 {
                continue;
            }
            let got = read_open(open, pml4, base, len as usize);
            if got < 0 {
                sched::fdtable::open_put(open);
                return if total > 0 { total } else { got };
            }
            total += got;
            // A short read means the stream is momentarily empty (or at EOF);
            // do not touch the next iovec.
            if (got as u64) < len {
                sched::fdtable::open_put(open);
                return total;
            }
        }
        first += n;
    }
    sched::fdtable::open_put(open);
    total
}

unsafe fn sys_info(ptr: u64) -> i64 {
    let ps = crate::pmm::stats();
    // Count directly: MAX_TASKS is 320, so a fixed 128-entry snapshot would
    // report a hard 128 for any busier system.
    let count = sched::task_count();
    let (_, w, h, pitch, bpp, _, _, _, _present) = console::fb_geometry();
    let info = SysInfo {
        uptime_ms: crate::pit::uptime_ms(),
        total_mem: ps.total,
        free_mem: ps.free,
        used_mem: ps.used,
        tsc_hz: crate::pit::tsc_hz(),
        cpu_count: crate::acpi::cpu_count(),
        tasks: count as u32,
        fb_width: w,
        fb_height: h,
        fb_pitch: pitch,
        fb_bpp: bpp,
        gui: sched::gui_active() as u32,
        _pad: 0,
    };
    if copy_struct(ptr, &info).is_err() {
        return EFAULT;
    }
    0
}

/// `SYS_MMAP_INFO` (108): native arena occupancy for the caller's address
/// space.  The kernel records one 4 KiB granule per live `mmap`/`mmap_fd`, so
/// `used` growing without bound across an alloc/free cycle is the signature of
/// a one-way arena.  `reserved` is always 0 on the current layout: the arena
/// starts exactly at `USER_MMAP_BASE` and 8191 page granules tile it with no
/// remainder.  It stays in the structure so a future layout can report an
/// untracked prefix without a version bump.
unsafe fn sys_mmap_info(ptr: u64) -> i64 {
    let t = mm_task();
    if t.is_null() || (*t).abi != 0 {
        return EINVAL;
    }
    let (used, free) = user::mmap_arena_usage(t);
    let info = user::MmapArenaInfo {
        version: user::MMAP_ARENA_INFO_VERSION,
        granule_size: user::MMAP_GRANULE_SIZE as u32,
        total: user::MMAP_GRANULES as u32,
        used,
        free,
        reserved: (user::MMAP_ARENA_START - user::USER_MMAP_BASE) as u32,
        base: user::MMAP_ARENA_START,
        limit: user::USER_MMAP_LIMIT,
    };
    if copy_struct(ptr, &info).is_err() {
        return EFAULT;
    }
    0
}

unsafe fn sys_fb_info(ptr: u64) -> i64 {
    let (addr, w, h, pitch, bpp, rm, gm, bm, present) = console::fb_geometry();
    let info = FbInfo {
        addr,
        width: w,
        height: h,
        pitch,
        bpp,
        red_mask: rm,
        green_mask: gm,
        blue_mask: bm,
        present,
        _pad: 0,
    };
    if copy_struct(ptr, &info).is_err() {
        return EFAULT;
    }
    0
}

unsafe fn sys_fb_map() -> i64 {
    let t = mm_task();
    if t.is_null() {
        return EINVAL;
    }
    if (*t).fb_mapped {
        return user::USER_FB_BASE as i64;
    }
    let (addr, _, h, pitch, _, _, _, _, present) = console::fb_geometry();
    if present == 0 || addr == 0 || pitch == 0 || h == 0 {
        return EINVAL;
    }
    let size = pitch as u64 * h as u64;
    if user::map_phys_range((*t).pml4, user::USER_FB_BASE, addr, size).is_err() {
        return ENOMEM;
    }
    (*t).fb_mapped = true;
    user::USER_FB_BASE as i64
}

unsafe fn sys_input(ptr: u64, max: usize, timeout_ms: u64) -> i64 {
    let pml4 = (*sched::current()).pml4;
    let max = max.min(64);
    let start = crate::pit::uptime_ms();
    let mut n = 0usize;
    loop {
        while n < max {
            let Some(ev) = crate::input::pop_event() else { break };
            let bytes = core::slice::from_raw_parts(
                &ev as *const crate::input::InputEvent as *const u8,
                core::mem::size_of::<crate::input::InputEvent>(),
            );
            let stride = core::mem::size_of::<crate::input::InputEvent>();
            if user::copy_to_user(pml4, ptr + (n * stride) as u64, bytes).is_err() {
                return EFAULT;
            }
            n += 1;
        }
        if n > 0 || timeout_ms == 0 || crate::pit::uptime_ms() - start >= timeout_ms {
            return n as i64;
        }
        sched::sleep_ms(2);
    }
}

unsafe fn sys_mmap(len: usize, prot: u32) -> i64 {
    sys_mmap_inner(len, prot, false)
}

/// Native demand-zero `mmap`: page tables only, no frames until first touch.
/// Used for thread stacks, where most of the reserved stack is never used.
unsafe fn sys_mmap_lazy(len: usize, prot: u32) -> i64 {
    sys_mmap_inner(len, prot, true)
}

unsafe fn sys_mmap_inner(len: usize, prot: u32, lazy: bool) -> i64 {
    if len == 0 {
        return EINVAL;
    }
    let len = (len + 4095) & !4095;
    let t = mm_task();
    if t.is_null() {
        return EINVAL;
    }
    // Reserve arena VA first: first-fit over the page occupancy bitmap, so a
    // `munmap`ed range is reusable instead of burning the bump pointer.
    let Some(addr) = user::mmap_arena_alloc(t, len as u64) else {
        return ENOMEM;
    };
    // Historical native `SYS_MMAP` interpretation: bit 0 is writable and bit
    // 1 is executable (the userland constants are the Linux PROT_* values,
    // but the kernel contract predates them).  Preserve it: apitest and the
    // browser write through `mmap(8192, 1)`.
    let writable = prot & 0x1 != 0 || prot == 0;
    let exec = prot & 0x2 != 0;
    let ok = if lazy {
        crate::vmm::map_zero_range((*t).pml4, addr, len as u64, writable, exec)
    } else {
        crate::vmm::map_eager_range((*t).pml4, addr, len as u64, writable, exec)
    };
    if !ok {
        // Partial page tables may remain; return the reservation so a later
        // mapping can retry the same range.
        let mut p = addr;
        while p < addr + len as u64 {
            crate::vmm::release_user_page((*t).pml4, p);
            p += 4096;
        }
        user::mmap_arena_release(t, addr, len as u64);
        return ENOMEM;
    }
    addr as i64
}

/// `SYS_MPROTECT` (94), M1 subset: `PROT_NONE` on untouched demand-zero pages
/// converts them to guard pages.  Guarding a page that already has a frame
/// would either leak it or require a full VMA/split implementation, so it
/// returns `ENOTSUP`; the thread-stack path only guards untouched pages.
/// Native `SYS_FUTEX` opcodes.
const FUTEX_WAIT: u64 = 0;
const FUTEX_WAKE: u64 = 1;
const FUTEX_REQUEUE: u64 = 2;
const NATIVE_FUTEX_WAITERS: usize = 256;

#[derive(Clone, Copy)]
struct FutexEntry {
    pml4: u64,
    addr: u64,
    task: u32,
}

impl FutexEntry {
    const fn empty() -> Self {
        FutexEntry {
            pml4: 0,
            addr: 0,
            task: 0,
        }
    }
}

static NATIVE_FUTEX_LOCK: crate::sync::IrqSpinLock = crate::sync::IrqSpinLock::new();
static mut NATIVE_FUTEX: [FutexEntry; NATIVE_FUTEX_WAITERS] =
    [const { FutexEntry::empty() }; NATIVE_FUTEX_WAITERS];

/// Live registrations in `NATIVE_FUTEX`.  `WAKE` on a word nobody waits on
/// (the overwhelmingly common case, and the benchmark row) returns 0 without
/// taking the lock or scanning 256 slots.  Every insert/remove keeps this
/// exact under `NATIVE_FUTEX_LOCK`.
static NATIVE_FUTEX_LIVE: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

#[inline]
fn native_futex_live() -> u32 {
    NATIVE_FUTEX_LIVE.load(core::sync::atomic::Ordering::Relaxed)
}

#[inline]
unsafe fn native_futex_clear(slot: usize) -> bool {
    if NATIVE_FUTEX[slot].task == 0 {
        false
    } else {
        NATIVE_FUTEX[slot] = FutexEntry::empty();
        NATIVE_FUTEX_LIVE.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
        true
    }
}

#[inline]
unsafe fn native_futex_install(slot: usize, e: FutexEntry) {
    NATIVE_FUTEX[slot] = e;
    NATIVE_FUTEX_LIVE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// Drop every native futex registration owned by a task slot.  Called from
/// task teardown so a recycled slot cannot be woken by a stale address.
pub fn native_futex_forget_task(slot: u32) {
    let _g = NATIVE_FUTEX_LOCK.lock();
    unsafe {
        for i in 0..NATIVE_FUTEX_WAITERS {
            if NATIVE_FUTEX[i].task == slot {
                native_futex_clear(i);
            }
        }
    }
}

/// Read a 4-byte futex word without taking a page fault.  The address was
/// validated at syscall entry; a demand-zero page has no value yet and is
/// reported as EFAULT.
unsafe fn futex_read_word(pml4: u64, addr: u64) -> Option<u32> {
    let pa = crate::vmm::translate(pml4, addr)?;
    Some(core::ptr::read_volatile(pa as *const u32))
}

unsafe fn futex_unregister(slot: usize, task: u32) {
    let _g = NATIVE_FUTEX_LOCK.lock();
    if NATIVE_FUTEX[slot].task == task {
        native_futex_clear(slot);
    }
}

/// `SYS_FUTEX` (92): WAIT(0), WAKE(1), REQUEUE(2) on a native user word.
/// This table is completely separate from the Linux futex implementation.
unsafe fn sys_futex(addr: u64, op: u64, val: u64, timeout_ms: u64, addr2: u64, nr: u64) -> i64 {
    if addr & 3 != 0 || addr < user::USER_BASE || addr >= user::USER_LIMIT {
        return EINVAL;
    }
    let t = sched::current();
    if t.is_null() || (*t).user == 0 || (*t).abi != 0 {
        return EINVAL;
    }
    let pml4 = (*t).pml4;
    match op {
        FUTEX_WAKE => {
            if native_futex_live() == 0 {
                // No waiter anywhere: nothing to scan, nothing to wake.
                return 0;
            }
            let want = val.min(u32::MAX as u64) as usize;
            let mut wake = [0u32; NATIVE_FUTEX_WAITERS];
            let mut n = 0usize;
            {
                let _g = NATIVE_FUTEX_LOCK.lock();
                for i in 0..NATIVE_FUTEX_WAITERS {
                    if n >= want {
                        break;
                    }
                    let e = &mut NATIVE_FUTEX[i];
                    if e.task != 0 && e.pml4 == pml4 && e.addr == addr {
                        wake[n] = e.task;
                        native_futex_clear(i);
                        n += 1;
                    }
                }
            }
            for slot in wake[..n].iter() {
                sched::wake_task_slot(*slot);
            }
            n as i64
        }
        FUTEX_REQUEUE => {
            if addr2 & 3 != 0 || addr2 < user::USER_BASE || addr2 >= user::USER_LIMIT {
                return EINVAL;
            }
            let want = nr.min(u32::MAX as u64) as usize;
            let _g = NATIVE_FUTEX_LOCK.lock();
            let mut moved = 0usize;
            for e in NATIVE_FUTEX.iter_mut() {
                if moved >= want {
                    break;
                }
                if e.task != 0 && e.pml4 == pml4 && e.addr == addr {
                    e.addr = addr2;
                    moved += 1;
                }
            }
            moved as i64
        }
        FUTEX_WAIT => {
            let want = val as u32;
            match futex_read_word(pml4, addr) {
                Some(v) if v == want => {}
                Some(_) => return EAGAIN,
                None => return EFAULT,
            }
            if timeout_ms == 0 {
                return ETIMEDOUT;
            }
            if crate::native_sig::pending() {
                return EINTR;
            }
            let deadline = if timeout_ms == u64::MAX {
                0
            } else {
                crate::pit::ticks().saturating_add(timeout_ms)
            };
            let slot;
            let mut wait_addr = addr;
            {
                let _g = NATIVE_FUTEX_LOCK.lock();
                let free = NATIVE_FUTEX.iter().position(|e| e.task == 0);
                let Some(free) = free else { return EAGAIN };
                native_futex_install(free, FutexEntry {
                    pml4,
                    addr: wait_addr,
                    task: (*t).id,
                });
                slot = free;
            }
            // Publish BLOCKED, then re-check both the value and the entry.  A
            // WAKE either removes the entry before we block (we then see it
            // gone and stay running) or sees BLOCKED and wakes us.
            sched::block_current(deadline);
            loop {
                let (gone, entry_addr) = {
                    let _g = NATIVE_FUTEX_LOCK.lock();
                    let e = NATIVE_FUTEX[slot];
                    // The slot may have been reused by another waiter after
                    // our wake: only `task == self` is our registration.
                    (e.task != (*t).id || e.pml4 != pml4, e.addr)
                };
                if gone {
                    sched::unblock_current();
                    return 0;
                }
                if entry_addr != wait_addr {
                    // REQUEUE moved us to another futex; keep sleeping there.
                    wait_addr = entry_addr;
                    sched::block_current(deadline);
                    continue;
                }
                let changed = futex_read_word(pml4, wait_addr) != Some(want);
                if changed {
                    futex_unregister(slot, (*t).id);
                    sched::unblock_current();
                    return EAGAIN;
                }
                sched::schedule();
                let (gone, entry_addr) = {
                    let _g = NATIVE_FUTEX_LOCK.lock();
                    let e = NATIVE_FUTEX[slot];
                    (e.task != (*t).id || e.pml4 != pml4, e.addr)
                };
                if gone {
                    return 0;
                }
                if entry_addr != wait_addr {
                    wait_addr = entry_addr;
                }
                if crate::native_sig::pending() {
                    futex_unregister(slot, (*t).id);
                    sched::unblock_current();
                    return EINTR;
                }
                if deadline != 0 && crate::pit::ticks() >= deadline {
                    futex_unregister(slot, (*t).id);
                    sched::unblock_current();
                    return ETIMEDOUT;
                }
                // Spurious wake or a successful requeue: block again.
                sched::block_current(deadline);
            }
        }
        _ => EINVAL,
    }
}

/// `SYS_MPROTECT` (94), M1 subset: `PROT_NONE` on untouched demand-zero pages
/// converts them to guard pages.  Guarding a page that already has a frame
/// would either leak it or require a full VMA/split implementation, so it
/// returns `ENOTSUP`; the thread-stack path only guards untouched pages.
unsafe fn sys_mprotect(addr: u64, len: usize, prot: u32) -> i64 {
    if addr < user::USER_BASE || len == 0 {
        return EINVAL;
    }
    let Some(end) = addr.checked_add(len as u64) else {
        return EINVAL;
    };
    if end > user::USER_LIMIT {
        return EINVAL;
    }
    if prot != 0 {
        return ENOTSUP;
    }
    let t = sched::current();
    if t.is_null() || (*t).user == 0 || (*t).abi != 0 {
        return EINVAL;
    }
    let pml4 = (*t).pml4;
    let mut p = addr & !0xfff;
    let end = (end + 0xfff) & !0xfff;
    while p < end {
        let Some(pte) = crate::vmm::leaf_pte_ptr(pml4, p) else {
            return EINVAL;
        };
        let e = *pte;
        if e & crate::vmm::PRESENT != 0 {
            return ENOTSUP;
        }
        if e & crate::vmm::ZERO == 0 && e & crate::vmm::GUARD == 0 {
            return EINVAL;
        }
        *pte = (e & !crate::vmm::ZERO) | crate::vmm::GUARD;
        crate::vmm::flush_page(p);
        p += 4096;
    }
    0
}

unsafe fn sys_munmap(addr: u64, len: usize) -> i64 {
    if addr < user::USER_MMAP_BASE || addr >= user::USER_MMAP_LIMIT || len == 0 {
        return EINVAL;
    }
    let t = mm_task();
    if t.is_null() {
        return EINVAL;
    }
    let Some(end) = addr.checked_add(len as u64) else {
        return EINVAL;
    };
    if end > user::USER_MMAP_LIMIT {
        return EINVAL;
    }
    let end = (end + 4095) & !4095;
    let mut p = addr & !4095;
    while p < end && p < user::USER_MMAP_LIMIT {
        // COW/COW_RO leaves drop a frame reference; SHARED leaves belong to a
        // memfd/file/DRM object and are only unmapped.
        crate::vmm::release_user_page((*t).pml4, p);
        p += 4096;
    }
    // Drop the DRM mapping records for this range.  A record owns a GEM
    // reference for the lifetime of the mapping; without this every imported
    // wl_drm buffer leaked a slot until process exit and a real Xwayland
    // desktop exhausted the bounded table.
    crate::drm::munmap((*t).pml4, addr, end - addr);
    // Return the range to the native arena.  Without this the arena is a
    // one-way bump pointer and a long-running native process (the desktop
    // launcher's 4 MiB overlay layer, window resize buffers, every shm pool
    // the compositor maps) dies of ENOMEM after a few cycles.
    user::mmap_arena_release(t, addr, len as u64);
    0
}

unsafe fn sys_pipe(fds_ptr: u64) -> i64 {
    let table = sched::task_fdtable(sched::current());
    if table.is_null() {
        return ENOMEM;
    }
    let Some(id) = crate::pipe::create() else { return ENOMEM };
    let ropen = sched::fdtable::open_new(crate::pipe::FD_PIPE_READ, id, 0, 0);
    if ropen.is_null() {
        crate::pipe::close_read(id);
        crate::pipe::close_write(id);
        return ENOMEM;
    }
    crate::pipe::open_read(id);
    let wopen = sched::fdtable::open_new(crate::pipe::FD_PIPE_WRITE, id, 0, 0);
    if wopen.is_null() {
        sched::fdtable::open_put(ropen);
        crate::pipe::close_write(id);
        return ENOMEM;
    }
    crate::pipe::open_write(id);
    let rf = match sched::fdtable::alloc(table, ropen, 0, sched::fdtable::FD_MIN_ALLOC) {
        Ok(fd) => fd,
        Err(e) => {
            sched::fdtable::open_put(ropen);
            sched::fdtable::open_put(wopen);
            return fd_err(e);
        }
    };
    let wf = match sched::fdtable::alloc(table, wopen, 0, sched::fdtable::FD_MIN_ALLOC) {
        Ok(fd) => fd,
        Err(e) => {
            sched::fdtable::open_put(wopen);
            let _ = sched::fdtable::close(table, rf);
            return fd_err(e);
        }
    };
    let fds = [rf, wf];
    let pml4 = (*sched::current()).pml4;
    let bytes = core::slice::from_raw_parts(fds.as_ptr() as *const u8, 8);
    if user::copy_to_user(pml4, fds_ptr, bytes).is_err() {
        let _ = sched::fdtable::close(table, rf);
        let _ = sched::fdtable::close(table, wf);
        return EFAULT;
    }
    0
}

unsafe fn sys_random(ptr: u64, len: usize) -> i64 {
    if len > 4096 {
        return EINVAL;
    }
    let mut buf = [0u8; 256];
    let pml4 = (*sched::current()).pml4;
    let mut done = 0usize;
    while done < len {
        let n = (len - done).min(buf.len());
        crate::random::fill(&mut buf[..n]);
        if user::copy_to_user(pml4, ptr + done as u64, &buf[..n]).is_err() {
            return EFAULT;
        }
        done += n;
    }
    len as i64
}

unsafe fn sys_ps(ptr: u64, max: usize) -> i64 {
    // PS_ENTRIES bounds the scratch arrays.  They used to be two fixed
    // 128-entry arrays on the kernel stack (15,368 B of the 64 KiB slot); a
    // `ps` call should not spend a quarter of the stack on a reusable
    // snapshot, so both live on the heap and fail closed on ENOMEM.
    const PS_ENTRIES: usize = 128;
    let max = max.min(PS_ENTRIES);
    if max == 0 {
        return 0;
    }
    let mut tasks: alloc::vec::Vec<sched::TaskInfo> = alloc::vec::Vec::new();
    if tasks.try_reserve_exact(max).is_err() {
        return ENOMEM;
    }
    tasks.resize(max, sched::TaskInfo::empty());
    let n = sched::get_tasks(&mut tasks[..max]);
    let mut out: alloc::vec::Vec<PsEntry> = alloc::vec::Vec::new();
    if out.try_reserve_exact(n).is_err() {
        return ENOMEM;
    }
    for t in &tasks[..n] {
        let mut e = PsEntry::empty();
        e.pid = t.pid;
        e.ppid = t.ppid;
        e.cpu_ticks = t.cpu_ticks;
        e.state = t.state;
        e.user = t.user as u8;
        e.prio = t.priority;
        e.name = t.name;
        out.push(e);
    }
    let bytes = core::slice::from_raw_parts(
        out.as_ptr() as *const u8,
        out.len() * core::mem::size_of::<PsEntry>(),
    );
    let pml4 = (*sched::current()).pml4;
    if user::copy_to_user(pml4, ptr, bytes).is_err() {
        return EFAULT;
    }
    out.len() as i64
}

unsafe fn sys_mkdir(path_ptr: u64, path_len: usize) -> i64 {
    let pml4 = (*sched::current()).pml4;
    let pathbuf = match user::read_user_path(pml4, path_ptr, path_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let path = match core::str::from_utf8(&pathbuf[..path_len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    match unsafe { vfs::mkdir_result(path) } {
        Ok(_) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

unsafe fn sys_unlink(path_ptr: u64, path_len: usize) -> i64 {
    let pml4 = (*sched::current()).pml4;
    let pathbuf = match user::read_user_path(pml4, path_ptr, path_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let path = match core::str::from_utf8(&pathbuf[..path_len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    match unsafe { vfs::unlink_result(path) } {
        Ok(_) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

unsafe fn sys_lseek(fd: i32, offset: i64, whence: usize) -> i64 {
    let table = sched::peek_fdtable(sched::current());
    let open = sched::fdtable::acquire(table, fd);
    if open.is_null() {
        return EBADF;
    }
    let kind = (*open).kind;
    let valid = sched::fdtable::file_node_valid(open);
    let size = match kind {
        crate::pipe::FD_FILE if valid => vfs::size((*open).node) as u64,
        crate::pipe::FD_MEMFD => crate::memfd::size((*open).pipe),
        _ => {
            sched::fdtable::open_put(open);
            return ESPIPE;
        }
    };
    let base = match whence {
        SEEK_SET => Some(0i64),
        SEEK_CUR => Some((*open).offset as i64),
        SEEK_END => Some(size as i64),
        _ => None,
    };
    let ret = match base {
        Some(base) => {
            let next = base.saturating_add(offset);
            if next < 0 {
                EINVAL
            } else {
                (*open).offset = next as u64;
                next
            }
        }
        None => EINVAL,
    };
    sched::fdtable::open_put(open);
    ret
}

unsafe fn sys_fstat(fd: i32, out: u64) -> i64 {
    let table = sched::peek_fdtable(sched::current());
    let open = sched::fdtable::acquire(table, fd);
    if open.is_null() {
        return EBADF;
    }
    let kind = (*open).kind;
    let id = (*open).pipe;
    let node = (*open).node;
    let valid = sched::fdtable::file_node_valid(open);
    sched::fdtable::open_put(open);
    let stat = match kind {
        crate::pipe::FD_FILE if valid => {
            let st = match vfs::stat_info(node) {
                Some(st) => st,
                None => return ENOENT,
            };
            Stat {
                size: st.size,
                kind: if st.is_dir { 1 } else { 0 },
                _pad: 0,
            }
        }
        crate::pipe::FD_MEMFD => Stat {
            size: crate::memfd::size(id),
            kind: 0,
            _pad: 0,
        },
        // Character devices and PTYs report size 0 and kind 2.
        crate::pipe::FD_DEV
        | crate::pipe::FD_PTY_MASTER
        | crate::pipe::FD_PTY_SLAVE => Stat {
            size: 0,
            kind: 2,
            _pad: 0,
        },
        _ => return EBADF,
    };
    match copy_struct(out, &stat) {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

unsafe fn sys_ftruncate(fd: i32, len: u64) -> i64 {
    let table = sched::peek_fdtable(sched::current());
    let open = sched::fdtable::acquire(table, fd);
    if open.is_null() {
        return EBADF;
    }
    let kind = (*open).kind;
    let id = (*open).pipe;
    let node = (*open).node;
    let acc = ((*open).flags & sched::fdtable::O_ACCMODE) as usize;
    let valid = sched::fdtable::file_node_valid(open);
    sched::fdtable::open_put(open);
    if acc == O_RDONLY {
        return EBADF;
    }
    match kind {
        crate::pipe::FD_FILE if valid => match vfs::truncate_node_result(node, len) {
            Ok(()) => 0,
            Err(e) => crate::mount::errno(e),
        },
        crate::pipe::FD_MEMFD => match crate::memfd::truncate(id, len) {
            Ok(()) => 0,
            Err(e) => native_err(e as i64),
        },
        _ => EBADF,
    }
}

unsafe fn sys_rmdir(path_ptr: u64, path_len: usize) -> i64 {
    let pml4 = (*sched::current()).pml4;
    let pathbuf = match user::read_user_path(pml4, path_ptr, path_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let path = match core::str::from_utf8(&pathbuf[..path_len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    match vfs::lookup_nofollow_result(path) {
        Ok(idx) if !vfs::is_dir(idx) => ENOTDIR,
        Ok(_) => match vfs::unlink_result(path) {
            Ok(()) => 0,
            Err(e) => crate::mount::errno(e),
        },
        Err(e) => crate::mount::errno(e),
    }
}

unsafe fn sys_chmod(path_ptr: u64, path_len: usize, mode: u64) -> i64 {
    let pml4 = (*sched::current()).pml4;
    let pathbuf = match user::read_user_path(pml4, path_ptr, path_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let path = match core::str::from_utf8(&pathbuf[..path_len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    match vfs::chmod_path(path, mode as u16) {
        Ok(()) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

unsafe fn sys_chown(path_ptr: u64, path_len: usize, uid: u64, gid: u64) -> i64 {
    let pml4 = (*sched::current()).pml4;
    let pathbuf = match user::read_user_path(pml4, path_ptr, path_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let path = match core::str::from_utf8(&pathbuf[..path_len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    let u = if uid as i64 == -1 { None } else { Some(uid as u32) };
    let g = if gid as i64 == -1 { None } else { Some(gid as u32) };
    match vfs::chown_path(path, u, g) {
        Ok(()) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

unsafe fn sys_link(old_ptr: u64, old_len: usize, new_ptr: u64, new_len: usize) -> i64 {
    let pml4 = (*sched::current()).pml4;
    let oldbuf = match user::read_user_path(pml4, old_ptr, old_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let newbuf = match user::read_user_path(pml4, new_ptr, new_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let old = match core::str::from_utf8(&oldbuf[..old_len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    let new = match core::str::from_utf8(&newbuf[..new_len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    match vfs::hard_link_result(old, new, false) {
        Ok(()) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

unsafe fn sys_symlink(
    target_ptr: u64,
    target_len: usize,
    link_ptr: u64,
    link_len: usize,
) -> i64 {
    let pml4 = (*sched::current()).pml4;
    let targetbuf = match user::read_user_path(pml4, target_ptr, target_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let linkbuf = match user::read_user_path(pml4, link_ptr, link_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let target = match core::str::from_utf8(&targetbuf[..target_len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    let link = match core::str::from_utf8(&linkbuf[..link_len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    match vfs::symlink_result(target, link) {
        Ok(_) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

unsafe fn sys_readlink(path_ptr: u64, path_len: usize, buf: u64, size: usize) -> i64 {
    let pml4 = (*sched::current()).pml4;
    let pathbuf = match user::read_user_path(pml4, path_ptr, path_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let path = match core::str::from_utf8(&pathbuf[..path_len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    let idx = match vfs::lookup_nofollow_result(path) {
        Ok(i) => i,
        Err(e) => return crate::mount::errno(e),
    };
    let mut target = [0u8; vfs::PATH_MAX];
    let len = match vfs::readlink_result(idx, &mut target) {
        Ok(n) => n,
        Err(e) => return crate::mount::errno(e),
    };
    let take = len.min(size);
    if take > 0 && user::copy_to_user(pml4, buf, &target[..take]).is_err() {
        return EFAULT;
    }
    take as i64
}

// ---------------------------------------------------------------------------
// Terminal / job control (native syscalls 58..67)
// ---------------------------------------------------------------------------

/// `ioctl` on a native descriptor.  Only PTY master/slave descriptions have a
/// handler; every other kind returns ENOTTY.  The command list and struct
/// layouts are the shared PTY core's (`TCGETS`/`TCSETS*`, `TIOCSCTTY`,
/// `TIOCNOTTY`, `TIOCGPGRP`/`TIOCSPGRP`, `TIOCGWINSZ`/`TIOCSWINSZ`,
/// `TIOCGPTN`/`TIOCSPTLCK`, `TCFLSH`, `FIONREAD`).
unsafe fn sys_ioctl(fd: i32, cmd: u32, arg: u64) -> i64 {
    const FIONREAD: u32 = 0x541B;
    // Native-only command on a PRIME/dma-buf descriptor: transfer the host
    // virgl rendering into the shared guest pages before a CPU compositor
    // reads them.  `arg` is reserved and must be zero.
    const FERRUM_DMABUF_SYNC: u32 = 0xFEFE_D001;
    let pml4 = (*sched::current()).pml4;
    let table = sched::peek_fdtable(sched::current());
    if table.is_null() {
        return if (0..=2).contains(&fd) { ENOTTY } else { EBADF };
    }
    let open = sched::fdtable::acquire(table, fd);
    if open.is_null() {
        return EBADF;
    }
    let kind = (*open).kind;
    let id = (*open).pipe;
    let offset = (*open).offset;
    sched::fdtable::open_put(open);
    match kind {
        crate::pipe::FD_PTY_MASTER | crate::pipe::FD_PTY_SLAVE => {
            let pid = sched::current_pid();
            let sid = sched::get_session(pid);
            let pgrp = sched::get_pgid(pid);
            let caller = crate::pty::Caller {
                sid,
                pgrp,
                leader: sid != 0 && sid == pid,
            };
            let master = kind == crate::pipe::FD_PTY_MASTER;
            match crate::pty::ioctl(id, master, cmd, arg, pml4, caller) {
                Ok(v) => v,
                Err(e) => match e {
                    -14 => EFAULT, // Linux EFAULT -> native EFAULT
                    -22 => EINVAL, // Linux EINVAL -> native EINVAL
                    other => other as i64,
                },
            }
        }
        // DRM/evdev/console descriptors use the driver core shared with the
        // Linux ABI.  Its Linux-numbered failures cross `native_err`.
        crate::pipe::FD_DEV => {
            native_err(crate::devfs::ioctl(id, offset, cmd, arg, pml4, false))
        }
        crate::pipe::FD_DMABUF if cmd == FERRUM_DMABUF_SYNC => {
            if arg != 0 {
                EINVAL
            } else {
                native_err(crate::drm::dmabuf_sync(id as u16))
            }
        }
        _ if cmd == FIONREAD => {
            let n = match kind {
                crate::pipe::FD_UNIX => crate::unix_socket::readable_count(id),
                crate::pipe::FD_PIPE_READ => crate::pipe::pending(id),
                crate::pipe::FD_MEMFD => {
                    crate::memfd::size(id).saturating_sub(offset) as usize
                }
                _ => 0,
            };
            if arg == 0 {
                EFAULT
            } else {
                let b = (n.min(i32::MAX as usize) as i32).to_le_bytes();
                if crate::linux::write_user(pml4, arg, &b).is_err() {
                    EFAULT
                } else {
                    0
                }
            }
        }
        _ => ENOTTY,
    }
}

unsafe fn sys_setsid() -> i64 {
    let pid = sched::current_pid();
    let Some(t) = sched::task_mut(pid) else {
        return ENOENT;
    };
    if (*t).abi != 0 || (*t).user == 0 || (*t).thread != 0 {
        return ENOENT;
    }
    // POSIX: a process-group leader cannot create a new session.  The native
    // table has no separate EPERM number; -1 (EINVAL) is documented.
    if (*t).pgid == pid {
        return EINVAL;
    }
    sched::set_pgid(pid, pid);
    sched::set_session(pid, pid);
    // A fresh session has no controlling terminal.
    if let Some((id, _)) = crate::pty::session_ctty(pid) {
        let _ = crate::pty::release_ctty(id, pid);
    }
    pid as i64
}

unsafe fn sys_getpgrp() -> i64 {
    sched::get_pgid(sched::current_pid()) as i64
}

unsafe fn sys_getsid(pid: i32) -> i64 {
    let target = if pid == 0 {
        sched::current_pid()
    } else if pid > 0 {
        pid as u32
    } else {
        return ENOENT;
    };
    match sched::task_mut(target) {
        Some(t) if (*t).abi == 0 && (*t).user != 0 => (*t).session as i64,
        _ => ENOENT,
    }
}

unsafe fn sys_setpgid(pid: i32, pgid: i32) -> i64 {
    let me = sched::current_pid();
    let target = if pid == 0 { me } else if pid > 0 { pid as u32 } else { return EINVAL };
    let Some(t) = sched::task_mut(target) else {
        return ENOENT;
    };
    if (*t).abi != 0 || (*t).user == 0 || (*t).thread != 0 {
        return ENOENT;
    }
    // A parent may place a child in a group; only the caller itself otherwise.
    if target != me && (*t).parent != me {
        return EINVAL;
    }
    let want = if pgid <= 0 { target } else { pgid as u32 };
    if want != target {
        match sched::task_mut(want) {
            Some(g) if (*g).abi == 0 && (*g).user != 0 => {}
            _ => return ENOENT,
        }
    }
    // A session leader cannot change groups, and a group in another session
    // cannot be joined.
    if (*t).session != 0 {
        if target == (*t).session {
            return EINVAL;
        }
        if want != target && sched::get_session(want) != (*t).session {
            return EINVAL;
        }
    }
    sched::set_pgid(target, want);
    0
}

fn encode_wait_status(ev: &sched::ChildEvent) -> u32 {
    match ev.kind {
        sched::WAIT_EVENT_EXIT => {
            if ev.sig != 0 {
                ev.sig as u32
            } else {
                ((ev.code as u32) & 0xff) << 8
            }
        }
        sched::WAIT_EVENT_STOP => ((ev.sig as u32) << 8) | 0x7f,
        _ => 0xffff,
    }
}

/// Native `wait` with stop/continue reporting.  Status uses the Linux wait
/// encoding so shell code can share `WIFEXITED`/`WIFSTOPPED` helpers:
/// exit `code << 8`, stopped `sig << 8 | 0x7f`, continued `0xffff`.
unsafe fn sys_wait_status(pid: i32, options: u32, status_ptr: u64) -> i64 {
    if options & !(WNOHANG | WUNTRACED | WCONTINUED) != 0 {
        return EINVAL;
    }
    if pid == 0 || pid < -1 {
        // Only "one child" and "any child" are supported in M1.
        return EINVAL;
    }
    let parent = sched::current_tgid();
    let pml4 = (*sched::current()).pml4;
    let want_stop = options & WUNTRACED != 0;
    let want_cont = options & WCONTINUED != 0;
    // Refuse a target that is not a native child instead of blocking forever
    // (a Linux child is not visible to this call by design).
    if !sched::has_native_child(parent, pid) {
        return ENOENT;
    }
    loop {
        if let Some(ev) = sched::find_native_child_event(parent, pid, want_stop, want_cont) {
            let status = encode_wait_status(&ev);
            if status_ptr != 0
                && user::copy_to_user(pml4, status_ptr, &status.to_le_bytes()).is_err()
            {
                return EFAULT;
            }
            if ev.kind == sched::WAIT_EVENT_EXIT {
                sched::reap(ev.pid);
            }
            return ev.pid as i64;
        }
        if options & WNOHANG != 0 {
            return 0;
        }
        if crate::native_sig::pending() {
            return EINTR;
        }
        // Block until a child changes state (or a signal wakes us).  The
        // event scan and the block are one scheduler critical section, so an
        // exit cannot be missed.
        let _ = sched::wait_native_child_event(parent, pid, want_stop, want_cont);
    }
}

unsafe fn sys_rename(
    old_ptr: u64,
    old_len: usize,
    new_ptr: u64,
    new_len: usize,
) -> i64 {
    let pml4 = (*sched::current()).pml4;
    let oldbuf = match user::read_user_path(pml4, old_ptr, old_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let newbuf = match user::read_user_path(pml4, new_ptr, new_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let old = match core::str::from_utf8(&oldbuf[..old_len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    let new = match core::str::from_utf8(&newbuf[..new_len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    match unsafe { vfs::rename_result(old, new) } {
        Ok(()) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

unsafe fn sys_clipboard_set(ptr: u64, len: usize) -> i64 {
    const MAX: usize = crate::clipboard::MAX_CLIPBOARD;
    if len > MAX {
        return EINVAL;
    }
    let mut buf = [0u8; MAX];
    let pml4 = (*sched::current()).pml4;
    if user::read_user(pml4, ptr, &mut buf[..len]).is_err() {
        return EFAULT;
    }
    match crate::clipboard::set(&buf[..len]) {
        Some(n) => n as i64,
        None => EINVAL,
    }
}

unsafe fn sys_clipboard_get(ptr: u64, max: usize) -> i64 {
    const MAX: usize = crate::clipboard::MAX_CLIPBOARD;
    let want = max.min(MAX);
    let mut buf = [0u8; MAX];
    let n = crate::clipboard::get(&mut buf[..want]);
    let pml4 = (*sched::current()).pml4;
    if user::copy_to_user(pml4, ptr, &buf[..n]).is_err() {
        return EFAULT;
    }
    n as i64
}

unsafe fn sys_write_file(path_ptr: u64, path_len: usize, data_ptr: u64, data_len: usize) -> i64 {
    if data_len > NATIVE_WRITE_FILE_MAX {
        return EINVAL;
    }
    let pml4 = (*sched::current()).pml4;
    let pathbuf = match user::read_user_path(pml4, path_ptr, path_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let path = match core::str::from_utf8(&pathbuf[..path_len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    // The whole-file helper now accepts up to `NATIVE_WRITE_FILE_MAX` (64 KiB),
    // so the payload is materialised on the heap in one buffer: chunking would
    // turn one FFS2 COW transaction into sixteen.  This matches the descriptor
    // write path, which materialises `FILE_WRITE_CHUNK` the same way.
    let mut buf: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    if buf.try_reserve_exact(data_len).is_err() {
        return ENOMEM;
    }
    buf.resize(data_len, 0);
    if data_len != 0 && user::read_user(pml4, data_ptr, &mut buf).is_err() {
        return EFAULT;
    }
    let idx = match unsafe { vfs::create_file_result(path) } {
        Ok(i) => i,
        Err(e) => return crate::mount::errno(e),
    };
    match unsafe { vfs::write_node_result(idx, &buf) } {
        Ok(_) => data_len as i64,
        Err(e) => crate::mount::errno(e),
    }
}

// ---------------------------------------------------------------------------
// Mount syscalls (39..41)
// ---------------------------------------------------------------------------

unsafe fn sys_mount(
    source_ptr: u64,
    source_len: usize,
    target_ptr: u64,
    target_len: usize,
    flags: u64,
) -> i64 {
    if flags & !1 != 0 {
        return EINVAL;
    }
    let pml4 = (*sched::current()).pml4;
    let src = match user::read_user_path(pml4, source_ptr, source_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let dst = match user::read_user_path(pml4, target_ptr, target_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let source = match core::str::from_utf8(&src[..source_len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    let target = match core::str::from_utf8(&dst[..target_len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    let volume = match crate::block::source_volume(source) {
        Ok(v) => v,
        Err(crate::block::BlockError::NoDevice) => return -19, // ENODEV
        Err(_) => return ENOENT,
    };
    match crate::vfs::mount_volume(volume, target, None, flags & 1 == 0, None) {
        Ok(_) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

unsafe fn sys_umount(target_ptr: u64, target_len: usize) -> i64 {
    let pml4 = (*sched::current()).pml4;
    let buf = match user::read_user_path(pml4, target_ptr, target_len) {
        Ok(p) => p,
        Err(e) => return e as i64,
    };
    let target = match core::str::from_utf8(&buf[..target_len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    match crate::vfs::umount(target) {
        Ok(()) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

unsafe fn sys_mounts(ptr: u64, max: usize) -> i64 {
    let max = max.min(16);
    let mut out: [MountInfo; 16] = [const {
        MountInfo {
            point: [0; 64],
            source: [0; 24],
            kind: 0,
            rw: 0,
            _pad: [0; 2],
            refs: 0,
            free_bytes: 0,
            total_bytes: 0,
        }
    }; 16];
    let mut n = 0usize;
    for i in 0..crate::mount::MAX_MOUNTS {
        if n >= max {
            break;
        }
        let Some(s) = crate::mount::summary(i as u8) else { continue };
        let point = s.point_str().as_bytes();
        let src = s.source_str().as_bytes();
        let pl = point.len().min(63);
        let sl = src.len().min(23);
        out[n].point[..pl].copy_from_slice(&point[..pl]);
        out[n].source[..sl].copy_from_slice(&src[..sl]);
        out[n].kind = match s.kind {
            crate::mount::FsKind::Mem => 0,
            // 1 is reserved: a retired filesystem kind, never reused.
            crate::mount::FsKind::Fat32 => 2,
            crate::mount::FsKind::FerrumFs2 => 3,
            crate::mount::FsKind::Devtmpfs => 4,
            crate::mount::FsKind::Ext4 => 5,
            crate::mount::FsKind::Exfat => 6,
            crate::mount::FsKind::Ntfs => 7,
        };
        out[n].rw = s.rw as u8;
        out[n].refs = s.refs;
        out[n].free_bytes = s.free_bytes;
        out[n].total_bytes = s.total_bytes;
        n += 1;
    }
    let bytes = core::slice::from_raw_parts(
        out.as_ptr() as *const u8,
        n * core::mem::size_of::<MountInfo>(),
    );
    let pml4 = (*sched::current()).pml4;
    if user::copy_to_user(pml4, ptr, bytes).is_err() {
        return EFAULT;
    }
    n as i64
}

// ---------------------------------------------------------------------------
// Networking syscalls (33..38)
// ---------------------------------------------------------------------------

/// Hold a temporary reference on a socket description.  The caller must
/// release it with `sched::fdtable::open_put` after the operation.
fn fd_socket_open(fd: i32) -> *mut sched::fdtable::OpenFile {
    let table = unsafe { sched::peek_fdtable(sched::current()) };
    let open = unsafe { sched::fdtable::acquire(table, fd) };
    if open.is_null() {
        return open;
    }
    if unsafe { (*open).kind } != crate::net::FD_SOCKET {
        unsafe { sched::fdtable::open_put(open) };
        return core::ptr::null_mut();
    }
    open
}

unsafe fn sys_socket(domain: u64, ty: u64, proto: u64) -> i64 {
    if domain == 1 {
        // AF_UNIX: SOCK_STREAM/DGRAM/SEQPACKET, optional NONBLOCK/CLOEXEC.
        if proto != 0 {
            return EINVAL;
        }
        let (base, status, cloexec) = match native_unix_type(ty) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let Some(id) = crate::unix_socket::create(base) else {
            return ENOMEM;
        };
        // Sockets are full-duplex: O_RDWR, plus SOCK_NONBLOCK if requested.
        return native_install_kind(crate::pipe::FD_UNIX, id, 0, status | 2, cloexec);
    }
    if domain != 2 {
        return EINVAL; // otherwise only AF_INET
    }
    let (kind, ip_proto) = match ty {
        1 => (crate::net::SOCK_TCP, 6),
        2 => (crate::net::SOCK_UDP, 17),
        _ => return EINVAL,
    };
    if proto != 0 && proto != ip_proto {
        return EINVAL;
    }
    if !crate::net::present() {
        return ENOSYS;
    }
    let Some(sid) = crate::net::socket_open(kind) else {
        return if crate::net::ready() { ENOMEM } else { EAGAIN };
    };
    let table = sched::task_fdtable(sched::current());
    if table.is_null() {
        crate::net::socket_close(sid);
        return ENOMEM;
    }
    let open = sched::fdtable::open_new(crate::net::FD_SOCKET, sid, 0, 0);
    if open.is_null() {
        crate::net::socket_close(sid);
        return ENOMEM;
    }
    match sched::fdtable::alloc(table, open, 0, sched::fdtable::FD_MIN_ALLOC) {
        Ok(fd) => fd as i64,
        Err(e) => {
            sched::fdtable::open_put(open); // closes the socket
            fd_err(e)
        }
    }
}

unsafe fn do_connect(sid: u16, ptr: u64, len: usize) -> i64 {
    if len < 16 {
        return EINVAL;
    }
    let pml4 = (*sched::current()).pml4;
    let mut sa = [0u8; 16];
    if user::read_user(pml4, ptr, &mut sa).is_err() {
        return EFAULT;
    }
    let family = u16::from_ne_bytes([sa[0], sa[1]]);
    if family != 2 && u16::from_be_bytes([sa[0], sa[1]]) != 2 {
        return EINVAL;
    }
    let port = u16::from_be_bytes([sa[2], sa[3]]);
    let ip = u32::from_be_bytes([sa[4], sa[5], sa[6], sa[7]]);
    if port == 0 || ip == 0 {
        return EINVAL;
    }
    if crate::net::socket_connect(sid, ip, port, 5000) {
        0
    } else {
        EAGAIN
    }
}

unsafe fn sys_connect(fd: i32, ptr: u64, len: usize) -> i64 {
    let table = sched::peek_fdtable(sched::current());
    let open = sched::fdtable::acquire(table, fd);
    if open.is_null() {
        return EBADF;
    }
    let ret = match (*open).kind {
        crate::net::FD_SOCKET => do_connect((*open).pipe, ptr, len),
        crate::pipe::FD_UNIX => {
            let pml4 = (*sched::current()).pml4;
            match unix_sockaddr_name(pml4, ptr, len) {
                Ok(name) if name.is_empty() => EINVAL,
                Ok(name) => match crate::unix_socket::connect((*open).pipe, &name) {
                    Ok(()) => 0,
                    Err(e) => native_err(e as i64),
                },
                Err(e) => e,
            }
        }
        _ => ENOTSOCK_NATIVE,
    };
    sched::fdtable::open_put(open);
    ret
}

unsafe fn do_send(sid: u16, ptr: u64, len: usize) -> i64 {
    if len == 0 {
        return 0;
    }
    if len > 1024 * 1024 {
        return EINVAL;
    }
    let pml4 = (*sched::current()).pml4;
    if crate::net::socket_is_udp(sid) {
        return udp_write_one(sid, pml4, ptr, len);
    }
    let mut buf = [0u8; 2048];
    let mut done = 0usize;
    while done < len {
        let n = (len - done).min(buf.len());
        if user::read_user(pml4, ptr + done as u64, &mut buf[..n]).is_err() {
            return EFAULT;
        }
        let w = crate::net::socket_send(sid, &buf[..n]);
        if w == 0 {
            if done == 0 {
                return EAGAIN;
            }
            break;
        }
        done += w;
        if w < n {
            break;
        }
    }
    done as i64
}

unsafe fn sys_send(fd: i32, ptr: u64, len: usize, flags: u64) -> i64 {
    let _ = flags;
    let open = fd_socket_open(fd);
    if open.is_null() {
        return EBADF;
    }
    let ret = do_send((*open).pipe, ptr, len);
    sched::fdtable::open_put(open);
    ret
}

unsafe fn do_recv(sid: u16, ptr: u64, len: usize) -> i64 {
    if len == 0 {
        return 0;
    }
    let pml4 = (*sched::current()).pml4;
    let want = len.min(8192);
    let mut buf = [0u8; 8192];
    let n = crate::net::socket_recv(sid, &mut buf[..want], 60_000);
    if n == -2 {
        return EAGAIN;
    }
    if n < 0 {
        return EBADF;
    }
    if user::copy_to_user(pml4, ptr, &buf[..n as usize]).is_err() {
        return EFAULT;
    }
    n
}

unsafe fn sys_recv(fd: i32, ptr: u64, len: usize, flags: u64) -> i64 {
    let _ = flags;
    let open = fd_socket_open(fd);
    if open.is_null() {
        return EBADF;
    }
    let ret = do_recv((*open).pipe, ptr, len);
    sched::fdtable::open_put(open);
    ret
}

unsafe fn sys_resolve(host_ptr: u64, len: usize, out_ptr: u64) -> i64 {
    if !crate::net::present() {
        return ENOSYS;
    }
    if len == 0 || len >= 256 {
        return EINVAL;
    }
    let pml4 = (*sched::current()).pml4;
    let mut buf = [0u8; 256];
    if user::read_user(pml4, host_ptr, &mut buf[..len]).is_err() {
        return EFAULT;
    }
    let host = match core::str::from_utf8(&buf[..len]) {
        Ok(s) => s,
        Err(_) => return EINVAL,
    };
    let ip = match crate::net::resolve(host) {
        Ok(ip) => ip,
        Err(_) => return ENOENT,
    };
    // Memory receives the address in network byte order.
    if user::copy_to_user(pml4, out_ptr, &ip.to_be_bytes()).is_err() {
        return EFAULT;
    }
    0
}

unsafe fn sys_netinfo(ptr: u64) -> i64 {
    let info = crate::net::netinfo();
    if copy_struct(ptr, &info).is_err() {
        return EFAULT;
    }
    0
}

// ---------------------------------------------------------------------------
// SYS_NETCTL (102) and SYS_HOSTNAME (103)
// ---------------------------------------------------------------------------

/// `SYS_HOSTNAME` request/response.  `version`/`size` must match this struct
/// (80 bytes); `len` is the used prefix of `name` (<= 64).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct HostnameBuf {
    pub version: u32,
    pub size: u32,
    pub len: u32,
    pub flags: u32,
    pub name: [u8; 64],
}
const _: () = assert!(core::mem::size_of::<HostnameBuf>() == 80);
const HOSTNAME_VERSION: u32 = 1;

unsafe fn sys_netctl(req_ptr: u64, resp_ptr: u64) -> i64 {
    use crate::net::{
        netctl_status, valid_static_ipv4, NetCtlReq, NetCtlResp, NETCTL_OP_DHCP,
        NETCTL_OP_GET, NETCTL_OP_SET, NETCTL_VERSION,
    };
    const REQ_SIZE: u32 = core::mem::size_of::<NetCtlReq>() as u32;
    let req: NetCtlReq = match read_user_struct(req_ptr) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if req.version != NETCTL_VERSION
        || req.size != REQ_SIZE
        || req.flags != 0
        || req._reserved != 0
    {
        return EINVAL;
    }
    let op = req.op;
    if op != NETCTL_OP_GET && op != NETCTL_OP_DHCP && op != NETCTL_OP_SET {
        return EINVAL;
    }
    let mut err = 0i64;
    if op == NETCTL_OP_GET {
        // Read-only status: succeeds even when no NIC is installed, with
        // `present=0` so callers can show the real state.
    } else if crate::cred::current().euid != 0 {
        err = EACCES;
    } else if op == NETCTL_OP_DHCP {
        if !crate::net::present() {
            err = ENODEV;
        } else if !crate::net::carrier_up() {
            // Live carrier, not the debounced view: a DHCP request on a
            // just-unplugged link must fail ENETDOWN immediately.
            err = ENETDOWN;
        } else {
            let timeout = if req.timeout_ms == 0 {
                5000
            } else {
                req.timeout_ms
                    .min(crate::net::NETCTL_DHCP_TIMEOUT_MAX_MS)
                    .max(1000)
            };
            if let Err(e) = crate::net::dhcp(timeout) {
                err = if e.starts_with("DHCP busy") {
                    EAGAIN
                } else if e.contains("link is down") {
                    ENETDOWN
                } else if e.contains("no supported NIC") {
                    ENODEV
                } else if e.contains("NAK") {
                    EACCES
                } else {
                    ETIMEDOUT
                };
            }
        }
    } else if !crate::net::present() {
        err = ENODEV;
    } else if !valid_static_ipv4(req.ip, req.mask, req.gw, req.dns) {
        err = EINVAL;
    } else if !crate::net::set_static(req.ip, req.mask, req.gw, req.dns) {
        err = ENODEV;
    }
    let resp: NetCtlResp = netctl_status(err as i32);
    if copy_struct(resp_ptr, &resp).is_err() {
        return EFAULT;
    }
    err
}

unsafe fn sys_hostname(op: u64, ptr: u64) -> i64 {
    const GET: u64 = 0;
    const SET: u64 = 1;
    let mut req: HostnameBuf = match read_user_struct(ptr) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if req.version != HOSTNAME_VERSION
        || req.size != core::mem::size_of::<HostnameBuf>() as u32
        || req.flags != 0
    {
        return EINVAL;
    }
    match op {
        GET => {
            let mut out = [0u8; 65];
            let n = crate::linux::initial_hostname(&mut out);
            req.name = [0; 64];
            req.name[..n.min(64)].copy_from_slice(&out[..n.min(64)]);
            req.len = n.min(64) as u32;
            if copy_struct(ptr, &req).is_err() {
                return EFAULT;
            }
            0
        }
        SET => {
            if crate::cred::current().euid != 0 {
                return EACCES;
            }
            let len = req.len as usize;
            if len == 0 || len > 64 || len > req.name.len() {
                return EINVAL;
            }
            if !crate::net::valid_hostname_bytes(&req.name[..len]) {
                return EINVAL;
            }
            if !crate::linux::set_initial_hostname(&req.name[..len]) {
                return EINVAL;
            }
            if copy_struct(ptr, &req).is_err() {
                return EFAULT;
            }
            0
        }
        _ => EINVAL,
    }
}

/// `SYS_PING` (109): one kernel-mediated echo probe.
///
/// The native table has no raw ICMP socket and no `sendto`/`recvfrom`, so
/// ring-3 reachability goes through the same `ping_echo_sized`/`ping6_echo`
/// client the kernel shell uses.  All validation and reason mapping lives in
/// `net::ping_request`; this handler only moves the two fixed-size structures
/// across the user boundary.  A malformed request still gets a zeroed
/// response so the caller can never read stale bytes from its own buffer.
///
/// No privilege gate: this is not a socket.  The caller cannot choose any
/// header field (the kernel owns the ICMP identifier, type, checksum and the
/// IP header), cannot send to more than the one address it names, and gets
/// back only `err`/`status`/`seq`/`payload_len`/`rtt_ms`.  There is no
/// spoofing primitive to gate, unlike a raw socket.
unsafe fn sys_ping(req_ptr: u64, resp_ptr: u64) -> i64 {
    use crate::net::{ping_request, PingReq, PingResp};
    let req: PingReq = match read_user_struct(req_ptr) {
        Ok(v) => v,
        Err(e) => {
            // A bad request pointer has no validated request to probe with;
            // still publish an explicit zeroed response when possible.
            let err = e as i32;
            let _ = copy_struct(resp_ptr, &PingResp::zeroed(err));
            return e;
        }
    };
    let resp = ping_request(&req);
    if copy_struct(resp_ptr, &resp).is_err() {
        return EFAULT;
    }
    resp.err as i64
}

/// `SYS_FS_TXN` (110): begin or finish a grouped-commit file transaction.
///
/// `op` 0 starts a batch on the writable FerrumFS2 mount and returns 0; `op`
/// 1 publishes it durably and returns 0.  A caller that sees an error keeps
/// its old unbatched behavior (for a root on memfs there is no batch to
/// start).  The transaction is owned by the calling process leader: an exit
/// or kill publishes whatever was written so the mount never stays
/// permanently in group-commit mode.
///
/// Available to both ABIs.  Only the thread-group leader may own a batch (a
/// sibling thread cannot start one), and the same task must finish it; a
/// Linux program that starts a batch and then exits is released by
/// `task_exit`, exactly like a native one.  This is what lets a Linux-ABI
/// workload (a package install, a profile write burst) group many file
/// mutations into one FFS2 generation instead of one commit per `write`.
unsafe fn sys_fs_txn(op: u64) -> i64 {
    // Native ABI failure encoding is the table's own small negative code
    // (`EINVAL` is -1 here, not -22).  Linux ABI failure encoding is the
    // Linux negative errno (-22), which libc's `syscall()` turns into -1 +
    // `errno`.  Returning the native value to a Linux task left `errno` at 0
    // and made a failed begin look like a successful non-zero result.
    let cur = sched::current();
    let abi = if cur.is_null() { 0 } else { (*cur).abi };
    const LINUX_EINVAL: i64 = -22;
    let err = |_code: i64| -> i64 {
        if abi == 0 {
            EINVAL
        } else {
            LINUX_EINVAL
        }
    };
    if cur.is_null() || (*cur).thread != 0 {
        return err(EINVAL);
    }
    // A Linux-ABI caller must own the batch it ends.  The mount layer already
    // checks the owner pid, so use the group leader's scheduler id for both
    // ABIs (`Task.id` is the pid for a leader).
    if (*cur).abi != 0 && (*cur).tgid != (*cur).id {
        return err(EINVAL);
    }
    let pid = (*cur).id;
    match op {
        0 => match crate::mount::ffs2_batch_begin(pid) {
            Ok(()) => 0,
            Err(_) => err(EINVAL),
        },
        1 => match crate::mount::ffs2_batch_end(pid) {
            Ok(()) => 0,
            Err(_) => err(EINVAL),
        },
        _ => err(EINVAL),
    }
}


// ---------------------------------------------------------------------------
// Native IPC and device syscalls (68..76; `ioctl` is 58)
// ---------------------------------------------------------------------------

const AF_UNIX: u64 = 1;
const SOCK_NONBLOCK: u64 = 0o4000;
const SOCK_CLOEXEC: u64 = 0o2000000;
const MSG_DONTWAIT: u64 = 0x40;
const MSG_CTRUNC: u32 = 0x8;
const MSG_TRUNC: u32 = 0x20;
const MSG_CMSG_CLOEXEC: u64 = 0x4000_0000;
const SCM_RIGHTS: i32 = 1;
const SOL_SOCKET: i32 = 1;
const MAP_SHARED: u32 = 0x01;
const MAP_PRIVATE: u32 = 0x02;
const PROT_WRITE: u32 = 0x2;
const PROT_EXEC: u32 = 0x4;
const POLLIN: u16 = 0x001;
const POLLOUT: u16 = 0x004;
const POLLHUP: u16 = 0x010;
const POLLNVAL: u16 = 0x020;

/// Decode a native `SOCK_*` type word into `(base type, status flags,
/// descriptor flags)`.  The numeric NONBLOCK/CLOEXEC bits match Linux so a
/// program can use the same constants on both ABIs.
fn native_unix_type(ty: u64) -> Result<(u8, u32, u32), i64> {
    let base = (ty & 0xf) as u8;
    if !matches!(base, 1 | 2 | 5) {
        return Err(EINVAL);
    }
    if ty & !(0xf | SOCK_NONBLOCK | SOCK_CLOEXEC) != 0 {
        return Err(EINVAL);
    }
    let status = if ty & SOCK_NONBLOCK != 0 {
        sched::fdtable::O_NONBLOCK
    } else {
        0
    };
    let cloexec = if ty & SOCK_CLOEXEC != 0 {
        sched::fdtable::FD_CLOEXEC
    } else {
        0
    };
    Ok((base, status, cloexec))
}

/// Parse a native `sockaddr_un` (`u16 family`, then up to 108 name bytes).
/// Abstract names keep their leading NUL, filesystem names stop at NUL.
unsafe fn unix_sockaddr_name(pml4: u64, ptr: u64, len: usize) -> Result<alloc::vec::Vec<u8>, i64> {
    if ptr == 0 || !(2..=110).contains(&len) {
        return Err(EINVAL);
    }
    let mut raw = [0u8; 110];
    if user::read_user(pml4, ptr, &mut raw[..len]).is_err() {
        return Err(EFAULT);
    }
    let family = u16::from_le_bytes([raw[0], raw[1]]);
    if family as u64 != AF_UNIX {
        return Err(EINVAL);
    }
    let plen = (len - 2).min(108);
    if plen == 0 {
        return Ok(alloc::vec::Vec::new());
    }
    if raw[2] == 0 {
        return Ok(raw[2..2 + plen].to_vec());
    }
    let mut out = alloc::vec::Vec::new();
    for &b in &raw[2..2 + plen] {
        if b == 0 {
            break;
        }
        out.push(b);
    }
    Ok(out)
}

/// Write a `sockaddr_un`.  `lenptr` may be null, in which case the full
/// address is written to `ptr` without a length update.
unsafe fn unix_sockaddr_out(
    pml4: u64,
    ptr: u64,
    lenptr: u64,
    name: &[u8],
    namelen: u8,
) -> i64 {
    let name = &name[..namelen as usize];
    let abstract_ns = !name.is_empty() && name[0] == 0;
    let mut b = [0u8; 110];
    b[0..2].copy_from_slice(&(AF_UNIX as u16).to_le_bytes());
    let mut plen = name.len().min(108);
    b[2..2 + plen].copy_from_slice(&name[..plen]);
    if !abstract_ns && plen < 108 {
        b[2 + plen] = 0;
        plen += 1;
    }
    let actual = (2 + plen) as u32;
    if lenptr != 0 {
        let mut capb = [0u8; 4];
        if user::read_user(pml4, lenptr, &mut capb).is_err() {
            return EFAULT;
        }
        let cap = u32::from_le_bytes(capb) as usize;
        if ptr != 0 {
            let n = cap.min(2 + plen);
            if n > 0 && user::copy_to_user(pml4, ptr, &b[..n]).is_err() {
                return EFAULT;
            }
        }
        if user::copy_to_user(pml4, lenptr, &actual.to_le_bytes()).is_err() {
            return EFAULT;
        }
    } else if ptr != 0 && user::copy_to_user(pml4, ptr, &b[..2 + plen]).is_err() {
        return EFAULT;
    }
    0
}

unsafe fn sys_socketpair(domain: u64, ty: u64, proto: u64, fds_ptr: u64) -> i64 {
    if domain != AF_UNIX {
        return EINVAL;
    }
    if proto != 0 {
        return EINVAL;
    }
    let (base, status, cloexec) = match native_unix_type(ty) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let Some(a) = crate::unix_socket::create(base) else {
        return ENOMEM;
    };
    let Some(b) = crate::unix_socket::create(base) else {
        crate::unix_socket::release(a);
        return ENOMEM;
    };
    if let Err(e) = crate::unix_socket::pair(a, b) {
        crate::unix_socket::release(a);
        crate::unix_socket::release(b);
        return native_err(e as i64);
    }
    let fa = native_install_kind(crate::pipe::FD_UNIX, a, 0, status | 2, cloexec);
    if fa < 0 {
        crate::unix_socket::release(b);
        return fa;
    }
    let fb = native_install_kind(crate::pipe::FD_UNIX, b, 0, status | 2, cloexec);
    if fb < 0 {
        let _ = sys_close(fa as i32);
        return fb;
    }
    let pml4 = (*sched::current()).pml4;
    let mut pair = [0u8; 8];
    pair[0..4].copy_from_slice(&(fa as i32).to_le_bytes());
    pair[4..8].copy_from_slice(&(fb as i32).to_le_bytes());
    if user::copy_to_user(pml4, fds_ptr, &pair).is_err() {
        let _ = sys_close(fa as i32);
        let _ = sys_close(fb as i32);
        return EFAULT;
    }
    0
}

unsafe fn sys_bind(fd: i32, ptr: u64, len: usize) -> i64 {
    let table = sched::peek_fdtable(sched::current());
    let open = sched::fdtable::acquire(table, fd);
    if open.is_null() {
        return EBADF;
    }
    let ret = if (*open).kind != crate::pipe::FD_UNIX {
        ENOTSOCK_NATIVE
    } else {
        let pml4 = (*sched::current()).pml4;
        match unix_sockaddr_name(pml4, ptr, len) {
            Ok(name) if name.is_empty() => EINVAL,
            Ok(name) => match crate::unix_socket::bind((*open).pipe, &name) {
                Ok(()) => 0,
                Err(e) => native_err(e as i64),
            },
            Err(e) => e,
        }
    };
    sched::fdtable::open_put(open);
    ret
}

unsafe fn sys_listen(fd: i32, backlog: u32) -> i64 {
    let table = sched::peek_fdtable(sched::current());
    let open = sched::fdtable::acquire(table, fd);
    if open.is_null() {
        return EBADF;
    }
    let ret = if (*open).kind != crate::pipe::FD_UNIX {
        ENOTSOCK_NATIVE
    } else {
        match crate::unix_socket::listen((*open).pipe, backlog) {
            Ok(()) => 0,
            Err(e) => native_err(e as i64),
        }
    };
    sched::fdtable::open_put(open);
    ret
}

unsafe fn sys_accept(fd: i32, addr_ptr: u64, lenptr: u64) -> i64 {
    let table = sched::peek_fdtable(sched::current());
    let open = sched::fdtable::acquire(table, fd);
    if open.is_null() {
        return EBADF;
    }
    if (*open).kind != crate::pipe::FD_UNIX {
        sched::fdtable::open_put(open);
        return ENOTSOCK_NATIVE;
    }
    let nonblock = (*open).flags & sched::fdtable::O_NONBLOCK != 0;
    let timeout = if nonblock { 0 } else { 60_000 };
    let child = match crate::unix_socket::accept_wait((*open).pipe, timeout) {
        Ok(Some(id)) => id,
        Ok(None) => {
            sched::fdtable::open_put(open);
            return EAGAIN;
        }
        Err(e) => {
            let r = native_err(e as i64);
            sched::fdtable::open_put(open);
            return r;
        }
    };
    sched::fdtable::open_put(open);
    if addr_ptr != 0 {
        if let Some((name, nlen)) = crate::unix_socket::peer_name(child) {
            let pml4 = (*sched::current()).pml4;
            let r = unix_sockaddr_out(pml4, addr_ptr, lenptr, &name, nlen);
            if r < 0 {
                crate::unix_socket::release(child);
                return r;
            }
        }
    }
    native_install_kind(crate::pipe::FD_UNIX, child, 0, 2, 0)
}

/// Linux-style `msghdr` (56 bytes) used by the native ABI too:
/// `name, namelen, pad, iov, iovlen, control, controllen, flags, pad`.
#[repr(C)]
struct NativeMsgHdr {
    name: u64,
    namelen: u32,
    _pad: u32,
    iov: u64,
    iovlen: u64,
    control: u64,
    controllen: u64,
    flags: u32,
    _pad2: u32,
}

unsafe fn read_native_msghdr(pml4: u64, ptr: u64) -> Result<NativeMsgHdr, i64> {
    if ptr == 0 {
        return Err(EFAULT);
    }
    let mut b = [0u8; 56];
    if user::read_user(pml4, ptr, &mut b).is_err() {
        return Err(EFAULT);
    }
    Ok(NativeMsgHdr {
        name: u64::from_le_bytes(b[0..8].try_into().unwrap()),
        namelen: u32::from_le_bytes(b[8..12].try_into().unwrap()),
        _pad: 0,
        iov: u64::from_le_bytes(b[16..24].try_into().unwrap()),
        iovlen: u64::from_le_bytes(b[24..32].try_into().unwrap()),
        control: u64::from_le_bytes(b[32..40].try_into().unwrap()),
        controllen: u64::from_le_bytes(b[40..48].try_into().unwrap()),
        flags: u32::from_le_bytes(b[48..52].try_into().unwrap()),
        _pad2: 0,
    })
}

unsafe fn native_iov_in(
    pml4: u64,
    iov: u64,
    iovlen: u64,
    max: usize,
) -> Result<alloc::vec::Vec<u8>, i64> {
    if iovlen > 64 {
        return Err(EINVAL);
    }
    let mut total = 0usize;
    let mut lens: alloc::vec::Vec<(u64, usize)> = alloc::vec::Vec::new();
    for i in 0..iovlen {
        let Some(va) = iov.checked_add(i.saturating_mul(16)) else {
            return Err(EFAULT);
        };
        let mut b = [0u8; 16];
        if user::read_user(pml4, va, &mut b).is_err() {
            return Err(EFAULT);
        }
        let base = u64::from_le_bytes(b[0..8].try_into().unwrap());
        let len = u64::from_le_bytes(b[8..16].try_into().unwrap());
        if len > max as u64 {
            return Err(EINVAL);
        }
        total = total.checked_add(len as usize).ok_or(EINVAL)?;
        if total > max {
            return Err(EINVAL);
        }
        lens.push((base, len as usize));
    }
    let mut out = alloc::vec![0u8; total];
    let mut off = 0usize;
    for (base, len) in lens {
        if len > 0 {
            if user::read_user(pml4, base, &mut out[off..off + len]).is_err() {
                return Err(EFAULT);
            }
            off += len;
        }
    }
    Ok(out)
}

unsafe fn native_iov_out(
    pml4: u64,
    iov: u64,
    iovlen: u64,
    data: &[u8],
) -> Result<usize, i64> {
    if iovlen > 64 {
        return Err(EINVAL);
    }
    let mut off = 0usize;
    for i in 0..iovlen {
        if off >= data.len() {
            break;
        }
        let Some(va) = iov.checked_add(i.saturating_mul(16)) else {
            return Err(EFAULT);
        };
        let mut b = [0u8; 16];
        if user::read_user(pml4, va, &mut b).is_err() {
            return Err(EFAULT);
        }
        let base = u64::from_le_bytes(b[0..8].try_into().unwrap());
        let len = u64::from_le_bytes(b[8..16].try_into().unwrap()) as usize;
        let n = len.min(data.len() - off);
        if n > 0 {
            if user::copy_to_user(pml4, base, &data[off..off + n]).is_err() {
                return Err(EFAULT);
            }
            off += n;
        }
    }
    Ok(off)
}

/// Parse `SCM_RIGHTS` from a native control buffer.  Every returned
/// description already owns a reference; on error all are released.
unsafe fn native_control_fds(
    pml4: u64,
    ptr: u64,
    len: usize,
) -> Result<alloc::vec::Vec<*mut sched::fdtable::OpenFile>, i64> {
    let mut out: alloc::vec::Vec<*mut sched::fdtable::OpenFile> = alloc::vec::Vec::new();
    if ptr == 0 || len == 0 {
        return Ok(out);
    }
    if len > 1024 {
        return Err(EINVAL);
    }
    let mut buf = alloc::vec![0u8; len];
    if user::read_user(pml4, ptr, &mut buf).is_err() {
        return Err(EFAULT);
    }
    let table = sched::peek_fdtable(sched::current());
    let mut off = 0usize;
    while off + 16 <= len {
        let clen = u64::from_le_bytes(buf[off..off + 8].try_into().unwrap()) as usize;
        let level = i32::from_le_bytes(buf[off + 8..off + 12].try_into().unwrap());
        let typ = i32::from_le_bytes(buf[off + 12..off + 16].try_into().unwrap());
        if clen < 16 || off + clen > len {
            for f in out.drain(..) {
                sched::fdtable::open_put(f);
            }
            return Err(EINVAL);
        }
        if level == SOL_SOCKET && typ == SCM_RIGHTS {
            let n = (clen - 16) / 4;
            if n > crate::unix_socket::MAX_FDS_PER_MSG {
                for f in out.drain(..) {
                    sched::fdtable::open_put(f);
                }
                return Err(EINVAL);
            }
            for k in 0..n {
                let pos = off + 16 + k * 4;
                let fd = i32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap());
                let open = sched::fdtable::acquire(table, fd);
                if open.is_null() {
                    for f in out.drain(..) {
                        sched::fdtable::open_put(f);
                    }
                    return Err(EBADF);
                }
                out.push(open);
            }
        }
        off += (clen + 7) & !7;
    }
    Ok(out)
}

unsafe fn sys_sendmsg(fd: i32, hdr_ptr: u64, flags: u64) -> i64 {
    let table = sched::peek_fdtable(sched::current());
    let open = sched::fdtable::acquire(table, fd);
    if open.is_null() {
        return EBADF;
    }
    if (*open).kind != crate::pipe::FD_UNIX {
        sched::fdtable::open_put(open);
        return ENOTSOCK_NATIVE;
    }
    let pml4 = (*sched::current()).pml4;
    let mh = match read_native_msghdr(pml4, hdr_ptr) {
        Ok(m) => m,
        Err(e) => {
            sched::fdtable::open_put(open);
            return e;
        }
    };
    let data = match native_iov_in(pml4, mh.iov, mh.iovlen, 1024 * 1024) {
        Ok(d) => d,
        Err(e) => {
            sched::fdtable::open_put(open);
            return e;
        }
    };
    let dest = if mh.name != 0 && mh.namelen > 1 {
        match unix_sockaddr_name(pml4, mh.name, mh.namelen as usize) {
            Ok(n) if !n.is_empty() => Some(n),
            Ok(_) => {
                sched::fdtable::open_put(open);
                return EINVAL;
            }
            Err(e) => {
                sched::fdtable::open_put(open);
                return e;
            }
        }
    } else {
        None
    };
    let mut fds = match native_control_fds(pml4, mh.control, mh.controllen.min(1024) as usize) {
        Ok(v) => v,
        Err(e) => {
            sched::fdtable::open_put(open);
            return e;
        }
    };
    let nb = (*open).flags & sched::fdtable::O_NONBLOCK != 0 || flags & MSG_DONTWAIT != 0;
    let id = (*open).pipe;
    let ret = match crate::unix_socket::send(id, dest.as_deref(), &data, &mut fds, nb) {
        Ok(n) => n as i64,
        Err(e) => {
            // `send` only takes ownership of the descriptors on success.
            for passed in fds.drain(..) {
                sched::fdtable::open_put(passed);
            }
            native_err(e as i64)
        }
    };
    sched::fdtable::open_put(open);
    ret
}

unsafe fn sys_recvmsg(fd: i32, hdr_ptr: u64, flags: u64) -> i64 {
    let table = sched::peek_fdtable(sched::current());
    let open = sched::fdtable::acquire(table, fd);
    if open.is_null() {
        return EBADF;
    }
    if (*open).kind != crate::pipe::FD_UNIX {
        sched::fdtable::open_put(open);
        return ENOTSOCK_NATIVE;
    }
    let pml4 = (*sched::current()).pml4;
    let mh = match read_native_msghdr(pml4, hdr_ptr) {
        Ok(m) => m,
        Err(e) => {
            sched::fdtable::open_put(open);
            return e;
        }
    };
    if mh.iovlen > 64 {
        sched::fdtable::open_put(open);
        return EINVAL;
    }
    // Capacity from the caller's iovecs, so the core can truncate a datagram
    // exactly once.
    let mut cap = 0usize;
    for i in 0..mh.iovlen.min(64) {
        let Some(va) = mh.iov.checked_add(i.saturating_mul(16)) else {
            sched::fdtable::open_put(open);
            return EFAULT;
        };
        let mut b = [0u8; 16];
        if user::read_user(pml4, va, &mut b).is_err() {
            sched::fdtable::open_put(open);
            return EFAULT;
        }
        let len = u64::from_le_bytes(b[8..16].try_into().unwrap());
        cap = cap.saturating_add(len.min(64 * 1024) as usize);
    }
    let nb = (*open).flags & sched::fdtable::O_NONBLOCK != 0 || flags & MSG_DONTWAIT != 0;
    let id = (*open).pipe;
    let seg = match crate::unix_socket::recv(id, cap.max(1), nb) {
        Ok(Some(s)) => s,
        Ok(None) => {
            sched::fdtable::open_put(open);
            return EAGAIN;
        }
        Err(e) => {
            let r = native_err(e as i64);
            sched::fdtable::open_put(open);
            return r;
        }
    };
    sched::fdtable::open_put(open);
    if seg.eof && seg.data.is_empty() && seg.fds.is_empty() {
        return 0;
    }
    let mut send_flags = 0u32;
    if seg.truncated {
        send_flags |= MSG_TRUNC;
    }
    let mut control: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    let nfds = seg.fds.len();
    let rights_need = if nfds > 0 { 16 + nfds * 4 } else { 0 };
    let cap_ctrl = mh.controllen as usize;
    let have_ctrl = mh.control != 0 && cap_ctrl > 0;
    if rights_need > 0 {
        if !have_ctrl || cap_ctrl < rights_need {
            for passed in seg.fds.iter() {
                sched::fdtable::open_put(*passed);
            }
            send_flags |= MSG_CTRUNC;
        } else {
            let cloexec = if flags & MSG_CMSG_CLOEXEC != 0 {
                sched::fdtable::FD_CLOEXEC
            } else {
                0
            };
            let mut installed: alloc::vec::Vec<i32> = alloc::vec::Vec::new();
            let table = sched::task_fdtable(sched::current());
            if table.is_null() {
                for passed in seg.fds.iter() {
                    sched::fdtable::open_put(*passed);
                }
                return ENOMEM;
            }
            for passed in seg.fds.iter() {
                match sched::fdtable::alloc(table, *passed, cloexec, sched::fdtable::FD_MIN_ALLOC)
                {
                    Ok(nfd) => installed.push(nfd),
                    Err(_) => {
                        sched::fdtable::open_put(*passed);
                        send_flags |= MSG_CTRUNC;
                    }
                }
            }
            if !installed.is_empty() {
                let blen = 16 + installed.len() * 4;
                control.extend_from_slice(&(blen as u64).to_le_bytes());
                control.extend_from_slice(&SOL_SOCKET.to_le_bytes());
                control.extend_from_slice(&SCM_RIGHTS.to_le_bytes());
                for nfd in installed.iter() {
                    control.extend_from_slice(&nfd.to_le_bytes());
                }
            }
        }
    }
    if have_ctrl && !control.is_empty() {
        if user::copy_to_user(pml4, mh.control, &control).is_err() {
            return EFAULT;
        }
    }
    let got = match native_iov_out(pml4, mh.iov, mh.iovlen, &seg.data) {
        Ok(n) => n,
        Err(e) => return e,
    };
    if user::copy_to_user(pml4, hdr_ptr + 48, &send_flags.to_le_bytes()).is_err() {
        return EFAULT;
    }
    if mh.control != 0 {
        let actual = control.len() as u64;
        if user::copy_to_user(pml4, hdr_ptr + 40, &actual.to_le_bytes()).is_err() {
            return EFAULT;
        }
    }
    got as i64
}

unsafe fn sys_memfd_create(name_ptr: u64, name_len: usize, flags: u64) -> i64 {
    if flags & !((crate::memfd::MFD_CLOEXEC | crate::memfd::MFD_ALLOW_SEALING) as u64) != 0 {
        return EINVAL;
    }
    // The name is only validated: memfds are anonymous.
    if name_len >= 256 {
        return EINVAL;
    }
    if name_len > 0 {
        let pml4 = (*sched::current()).pml4;
        let mut raw = [0u8; 256];
        if user::read_user(pml4, name_ptr, &mut raw[..name_len]).is_err() {
            return EFAULT;
        }
    }
    let allow = flags & crate::memfd::MFD_ALLOW_SEALING as u64 != 0;
    let Some(id) = crate::memfd::create(flags as u32, allow) else {
        return ENOMEM;
    };
    let cloexec = if flags & crate::memfd::MFD_CLOEXEC as u64 != 0 {
        sched::fdtable::FD_CLOEXEC
    } else {
        0
    };
    // A memfd is read-write by construction (Linux creates it O_RDWR).
    native_install_kind(crate::pipe::FD_MEMFD, id, 0, 2, cloexec)
}

/// Map one physical page into a native address space.
unsafe fn native_map_page(pml4: u64, va: u64, pa: u64, writable: bool, exec: bool, shared: bool) -> bool {
    let mut flags = crate::vmm::PRESENT | crate::vmm::USER | crate::vmm::NX;
    if writable {
        flags |= crate::vmm::WRITE;
    }
    if exec {
        flags &= !crate::vmm::NX;
    }
    if shared {
        flags |= crate::vmm::SHARED;
    }
    crate::vmm::map_page(pml4, va, pa, flags, || crate::pmm::alloc_zeroed_page())
}

unsafe fn sys_mmap_fd(fd: i32, len: usize, prot: u32, flags: u32, offset: u64) -> i64 {
    if len == 0 {
        return EINVAL;
    }
    let Some(len) = len.checked_add(0xfff).map(|v| v & !0xfff) else {
        return ENOMEM;
    };
    if len > 32 * 1024 * 1024 {
        return ENOMEM;
    }
    if offset & 0xfff != 0 {
        return EINVAL;
    }
    let shared = flags & MAP_SHARED != 0;
    let private = flags & MAP_PRIVATE != 0;
    if shared == private || flags & !(MAP_SHARED | MAP_PRIVATE) != 0 {
        return EINVAL;
    }
    let t = mm_task();
    if t.is_null() {
        return EINVAL;
    }
    let pml4 = (*t).pml4;
    // Reserve the virtual range before touching any object: every failure
    // below has to return these granules to the arena or a repeated failing
    // map (full shm pool, bad offset) still leaks the window.
    let Some(base) = user::mmap_arena_alloc(t, len as u64) else {
        return ENOMEM;
    };
    let Some(end) = base.checked_add(len as u64) else {
        user::mmap_arena_release(t, base, len as u64);
        return ENOMEM;
    };
    let writable = prot & PROT_WRITE != 0;
    let exec = prot & PROT_EXEC != 0;
    let table = sched::peek_fdtable(sched::current());
    let open = sched::fdtable::acquire(table, fd);
    if open.is_null() {
        user::mmap_arena_release(t, base, len as u64);
        return EBADF;
    }
    let kind = (*open).kind;
    let id = (*open).pipe;
    let node = (*open).node;
    let valid = sched::fdtable::file_node_valid(open);
    sched::fdtable::open_put(open);
    if !valid {
        user::mmap_arena_release(t, base, len as u64);
        return EBADF;
    }

    // DRM dumb-buffer mappings own their pages and offset token.
    if kind == crate::pipe::FD_DEV {
        // devfs takes a u16 device id; the arena reservation must be released
        // on every early return from here on.
        let Some(d) = crate::devfs::info(id as u16) else {
            user::mmap_arena_release(t, base, len as u64);
            return ENODEV;
        };
        if d.role == crate::devfs::ROLE_DRM_HW {
            if !shared {
                user::mmap_arena_release(t, base, len as u64);
                return EINVAL;
            }
            let r = crate::drm_hw::mmap(pml4, base, len as u64, offset, writable);
            if r < 0 {
                user::mmap_arena_release(t, base, len as u64);
            }
            return native_err(r);
        }
        if d.role != crate::devfs::ROLE_DRM {
            user::mmap_arena_release(t, base, len as u64);
            return ENODEV;
        }
        if !shared {
            user::mmap_arena_release(t, base, len as u64);
            return EINVAL;
        }
        // `drm::mmap` takes the devfs device id, which is one of 19 slots, so
        // the u8 cast cannot truncate.  The arena hint is no longer a bump
        // pointer; the allocation is recorded in the per-task bitmap and is
        // released by munmap, so there is nothing to advance here.
        let r = crate::drm::mmap(pml4, id as u8, base, len as u64, offset, writable);
        if r < 0 {
            user::mmap_arena_release(t, base, len as u64);
        }
        return native_err(r);
    }

    // dma-buf mappings (wl_drm prime buffers from Xwayland's GPU glamor)
    // share the GEM physical pages.  The mapping holds a GEM reference, so
    // closing the received descriptor does not invalidate the pixels.
    if kind == crate::pipe::FD_DMABUF {
        if !shared {
            user::mmap_arena_release(t, base, len as u64);
            return EINVAL;
        }
        let r = crate::drm::mmap_dmabuf(pml4, id as u16, base, len as u64, offset, writable);
        if r < 0 {
            user::mmap_arena_release(t, base, len as u64);
        }
        return native_err(r);
    }

    let file_size = match kind {
        crate::pipe::FD_MEMFD => crate::memfd::size(id),
        crate::pipe::FD_FILE => vfs::size(node) as u64,
        _ => {
            user::mmap_arena_release(t, base, len as u64);
            return EBADF;
        }
    };
    if kind == crate::pipe::FD_MEMFD {
        let map_size = (file_size + 0xfff) & !0xfff;
        if offset.checked_add(len as u64).map_or(true, |e| e > map_size) {
            user::mmap_arena_release(t, base, len as u64);
            return ENOMEM;
        }
    }

    let mut mapped_pages = 0u32;
    let mut va = base;
    while va < end {
        let delta = va - base;
        let file_off = offset.saturating_add(delta);
        let mut is_shared = false;
        let pa = if shared {
            is_shared = true;
            let r = if kind == crate::pipe::FD_MEMFD {
                crate::memfd::page_for(id, (file_off / 4096) as usize)
            } else {
                crate::memfd::file_page(node, (file_off / 4096) as u32)
            };
            match r {
                Some(p) => p,
                None => {
                    native_unmap_range(pml4, base, va);
                    user::mmap_arena_release(t, base, len as u64);
                    return ENOMEM;
                }
            }
        } else {
            let Some(p) = crate::pmm::alloc_zeroed_page() else {
                native_unmap_range(pml4, base, va);
                user::mmap_arena_release(t, base, len as u64);
                return ENOMEM;
            };
            if kind == crate::pipe::FD_MEMFD {
                let dst = core::slice::from_raw_parts_mut(
                    crate::vmm::phys_to_virt(p) as *mut u8,
                    4096,
                );
                let _ = crate::memfd::read(id, file_off, dst);
            } else if file_off < file_size && file_off <= u32::MAX as u64 {
                let n = (file_size - file_off).min(4096) as usize;
                let dst = core::slice::from_raw_parts_mut(
                    crate::vmm::phys_to_virt(p) as *mut u8,
                    n,
                );
                let _ = vfs::read_at(node, file_off, dst);
            }
            p
        };
        if !native_map_page(pml4, va, pa, writable, exec, is_shared) {
            if !is_shared {
                crate::pmm::free_page(pa);
            }
            native_unmap_range(pml4, base, va);
            user::mmap_arena_release(t, base, len as u64);
            return ENOMEM;
        }
        if is_shared {
            mapped_pages += 1;
        }
        va += 4096;
    }
    if kind == crate::pipe::FD_MEMFD && shared && mapped_pages > 0 {
        crate::memfd::add_mapping_range(pml4, id, mapped_pages, base, end);
    }
    base as i64
}

/// Unmap `[start, end)` without freeing shared object pages.
unsafe fn native_unmap_range(pml4: u64, start: u64, end: u64) {
    let mut p = start;
    while p < end {
        crate::vmm::release_user_page(pml4, p);
        p += 4096;
    }
}

/// Translate one descriptor's readiness into the requested `revents` bits.
#[inline]
fn poll_revents(events: u16, r: (bool, bool, bool)) -> u16 {
    let (readable, writable, hup) = r;
    let mut rev = 0u16;
    if readable && events & POLLIN != 0 {
        rev |= POLLIN;
    }
    if writable && events & POLLOUT != 0 {
        rev |= POLLOUT;
    }
    if hup {
        rev |= POLLHUP;
    }
    rev
}

#[inline]
unsafe fn poll_fd_revents(table: *mut sched::fdtable::FdTable, fd: i32, events: u16) -> u16 {
    if fd < 0 {
        return 0;
    }
    let open = sched::fdtable::acquire(table, fd);
    if open.is_null() {
        return POLLNVAL;
    }
    let r = sched::fdtable::open_readiness(open).unwrap_or((false, false, false));
    sched::fdtable::open_put(open);
    poll_revents(events, r)
}

/// `poll(pollfd*, nfds, timeout_ms)`.
///
/// The whole descriptor array is copied in once and the `revents` array is
/// copied out once, in 64-entry chunks.  M1 walked the user page tables twice
/// per descriptor on every blocking iteration; a poll with N descriptors now
/// pays O(N/64) user copies instead of O(N) and does not re-read the array
/// when it wakes.  This matches Linux's snapshot-at-entry semantics.
unsafe fn sys_poll(fds_ptr: u64, nfds: usize, timeout_ms: i64) -> i64 {
    /// One user copy in/out per 64 `pollfd` entries instead of two copies per
    /// descriptor.
    const PFD_BATCH: usize = 64;
    if nfds > NATIVE_POLL_MAX || (nfds > 0 && fds_ptr == 0) {
        return EINVAL;
    }
    let pml4 = (*sched::current()).pml4;
    let now = crate::pit::ticks();
    let deadline = if timeout_ms < 0 {
        now.saturating_add(60_000)
    } else {
        now.saturating_add((timeout_ms as u64).min(60_000))
    };
    let nonblocking = timeout_ms == 0;
    let table = sched::peek_fdtable(sched::current());
    loop {
        let mut ready = 0i64;
        let mut base = 0usize;
        while base < nfds {
            let count = (nfds - base).min(PFD_BATCH);
            let Some(start_va) = fds_ptr.checked_add((base * 8) as u64) else {
                return EFAULT;
            };
            let bytes = count * 8;
            let mut buf = [0u8; PFD_BATCH * 8];
            if user::read_user(pml4, start_va, &mut buf[..bytes]).is_err() {
                return EFAULT;
            }
            for i in 0..count {
                let off = i * 8;
                let fd = i32::from_le_bytes([
                    buf[off], buf[off + 1], buf[off + 2], buf[off + 3],
                ]);
                let events = u16::from_le_bytes([buf[off + 4], buf[off + 5]]);
                let revents = if fd < 0 {
                    0
                } else {
                    let open = sched::fdtable::acquire(table, fd);
                    if open.is_null() {
                        POLLNVAL
                    } else {
                        let r = sched::fdtable::open_readiness(open)
                            .unwrap_or((false, false, false));
                        sched::fdtable::open_put(open);
                        let (readable, writable, hup) = r;
                        let mut rev = 0u16;
                        if readable && events & POLLIN != 0 {
                            rev |= POLLIN;
                        }
                        if writable && events & POLLOUT != 0 {
                            rev |= POLLOUT;
                        }
                        if hup {
                            rev |= POLLHUP;
                        }
                        rev
                    }
                };
                buf[off + 6..off + 8].copy_from_slice(&revents.to_le_bytes());
                if revents != 0 {
                    ready += 1;
                }
            }
            if user::copy_to_user(pml4, start_va, &buf[..bytes]).is_err() {
                return EFAULT;
            }
            base += count;
        }
        if ready > 0 || nonblocking || crate::pit::ticks() >= deadline {
            return ready;
        }
        // Yield to the scheduler: a blocking poll must never spin the BSP.
        sched::sleep_ms(2);
    }
}

// ---------------------------------------------------------------------------
// Registered poll sets (native ABI M2)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct PollSet {
    used: bool,
    pml4: u64,
    token: u32,
    n: u32,
    fds: [i32; NATIVE_POLLSET_FDS],
    events: [u16; NATIVE_POLLSET_FDS],
    /// Pinned open-file description per entry (registration holds a reference
    /// until the entry is invalidated or the set is freed).  `null` once the
    /// entry is stale.
    opens: [*mut sched::fdtable::OpenFile; NATIVE_POLLSET_FDS],
    /// Set when the registered descriptor was closed or replaced.  A stale
    /// entry reports `POLLNVAL` and never follows a reopened descriptor.
    stale: [bool; NATIVE_POLLSET_FDS],
}

const EMPTY_POLLSET: PollSet = PollSet {
    used: false,
    pml4: 0,
    token: 0,
    n: 0,
    fds: [0; NATIVE_POLLSET_FDS],
    events: [0; NATIVE_POLLSET_FDS],
    opens: [core::ptr::null_mut(); NATIVE_POLLSET_FDS],
    stale: [false; NATIVE_POLLSET_FDS],
};

struct PollSetTable {
    sets: [PollSet; NATIVE_POLLSET_SETS],
    next_token: u32,
}

static POLLSET_LOCK: crate::sync::IrqSpinLock = crate::sync::IrqSpinLock::new();
static mut POLLSET_TABLE: PollSetTable = PollSetTable {
    sets: [EMPTY_POLLSET; NATIVE_POLLSET_SETS],
    next_token: 1,
};

/// Number of live registered poll sets.  `close`/`dup2` consult this instead
/// of taking `POLLSET_LOCK` and scanning every slot when nothing is
/// registered, which is the normal case for the shell and browser.
static POLLSET_LIVE: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

#[inline]
fn any_pollset_live() -> bool {
    POLLSET_LIVE.load(core::sync::atomic::Ordering::Relaxed) != 0
}

#[inline]
unsafe fn pollset_table() -> &'static mut PollSetTable {
    &mut *core::ptr::addr_of_mut!(POLLSET_TABLE)
}

/// Resolve a user handle to a live set owned by `pml4`.  The handle carries a
/// 24-bit generation token, so a stale handle from a previous registration is
/// rejected instead of aliasing a reused slot.  Ownership is the address
/// space: a handle is not usable by a spawned child and dies with `exec`.
#[inline]
fn pollset_lookup(t: &PollSetTable, handle: u64, pml4: u64) -> Option<usize> {
    if handle > u32::MAX as u64 {
        return None;
    }
    let h = handle as u32;
    let slot = (h & 0xff) as usize;
    if slot == 0 || slot > NATIVE_POLLSET_SETS {
        return None;
    }
    let s = &t.sets[slot - 1];
    if !s.used || s.token != (h >> 8) || s.pml4 != pml4 {
        return None;
    }
    Some(slot - 1)
}

unsafe fn sys_pollset_register(ptr: u64, count: usize, flags: u64) -> i64 {
    if flags != 0 || count == 0 || count > NATIVE_POLLSET_FDS || ptr == 0 {
        return EINVAL;
    }
    let pml4 = (*sched::current()).pml4;
    let mut raw = [0u8; NATIVE_POLLSET_FDS * 8];
    if user::read_user(pml4, ptr, &mut raw[..count * 8]).is_err() {
        return EFAULT;
    }
    let table = sched::peek_fdtable(sched::current());
    let mut fds = [0i32; NATIVE_POLLSET_FDS];
    let mut events = [0u16; NATIVE_POLLSET_FDS];
    let mut opens: [*mut sched::fdtable::OpenFile; NATIVE_POLLSET_FDS] =
        [core::ptr::null_mut(); NATIVE_POLLSET_FDS];
    let stale = [false; NATIVE_POLLSET_FDS];
    for i in 0..count {
        let off = i * 8;
        let fd = i32::from_le_bytes(raw[off..off + 4].try_into().unwrap());
        let ev = u16::from_le_bytes([raw[off + 4], raw[off + 5]]);
        if fd < 0 {
            for p in &opens[..i] {
                sched::fdtable::open_put(*p);
            }
            return EBADF;
        }
        // `acquire` takes the reference registration keeps: resolving the
        // descriptor once here is the point of the API, and the pinned
        // description is what later waits evaluate.  A close/replace of the
        // descriptor invalidates the entry (see `native_pollset_invalidate`).
        let open = sched::fdtable::acquire(table, fd);
        if open.is_null() {
            for p in &opens[..i] {
                sched::fdtable::open_put(*p);
            }
            return EBADF;
        }
        opens[i] = open;
        fds[i] = fd;
        events[i] = ev;
    }
    let _g = POLLSET_LOCK.lock();
    let t = pollset_table();
    let Some(slot) = (0..NATIVE_POLLSET_SETS).find(|&i| !t.sets[i].used) else {
        drop(_g);
        for p in &opens[..count] {
            sched::fdtable::open_put(*p);
        }
        return ENOMEM;
    };
    let token = t.next_token.max(1);
    t.next_token = token.wrapping_add(1).max(1);
    let s = &mut t.sets[slot];
    s.used = true;
    s.pml4 = pml4;
    s.token = token;
    s.n = count as u32;
    s.fds = fds;
    s.events = events;
    s.opens = opens;
    s.stale = stale;
    POLLSET_LIVE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    (((token << 8) | (slot as u32 + 1)) as i64)
}

unsafe fn sys_pollset_wait(handle: u64, rev_ptr: u64, count: usize, timeout_ms: i64) -> i64 {
    let pml4 = (*sched::current()).pml4;
    let mut events = [0u16; NATIVE_POLLSET_FDS];
    let mut opens: [*mut sched::fdtable::OpenFile; NATIVE_POLLSET_FDS] =
        [core::ptr::null_mut(); NATIVE_POLLSET_FDS];
    let mut stale = [false; NATIVE_POLLSET_FDS];
    let n;
    {
        let _g = POLLSET_LOCK.lock();
        let t = pollset_table();
        let Some(slot) = pollset_lookup(t, handle, pml4) else {
            return EINVAL;
        };
        let s = &t.sets[slot];
        n = s.n as usize;
        events[..n].copy_from_slice(&s.events[..n]);
        // The set owns a reference to every live entry, so these pointers
        // stay valid after the lock is dropped.  Native address spaces have
        // no second thread that could free the set concurrently.
        opens[..n].copy_from_slice(&s.opens[..n]);
        stale[..n].copy_from_slice(&s.stale[..n]);
    }
    if count < n || (n > 0 && rev_ptr == 0) {
        return EINVAL;
    }
    let now = crate::pit::ticks();
    let deadline = if timeout_ms < 0 {
        now.saturating_add(60_000)
    } else {
        now.saturating_add((timeout_ms as u64).min(60_000))
    };
    let nonblocking = timeout_ms == 0;
    let mut revents = [0u16; NATIVE_POLLSET_FDS];
    loop {
        let mut ready = 0i64;
        for i in 0..n {
            revents[i] = if stale[i] || opens[i].is_null() {
                // Closed or replaced after registration: the registered
                // descriptor no longer names the pinned description.
                POLLNVAL
            } else {
                let r = sched::fdtable::open_readiness(opens[i])
                    .unwrap_or((false, false, false));
                poll_revents(events[i], r)
            };
            if revents[i] != 0 {
                ready += 1;
            }
        }
        if ready > 0 || nonblocking || crate::pit::ticks() >= deadline {
            let mut out = [0u8; NATIVE_POLLSET_FDS * 2];
            for i in 0..n {
                out[i * 2..i * 2 + 2].copy_from_slice(&revents[i].to_le_bytes());
            }
            if user::copy_to_user(pml4, rev_ptr, &out[..n * 2]).is_err() {
                return EFAULT;
            }
            return ready;
        }
        sched::sleep_ms(2);
    }
}

/// Release the pins a set holds and clear it.  Caller holds `POLLSET_LOCK`.
/// The returned pointers must be `open_put` after the lock is dropped.
unsafe fn pollset_take_pins(s: &mut PollSet) -> [*mut sched::fdtable::OpenFile; NATIVE_POLLSET_FDS] {
    let mut out = [core::ptr::null_mut(); NATIVE_POLLSET_FDS];
    for i in 0..NATIVE_POLLSET_FDS {
        out[i] = s.opens[i];
        s.opens[i] = core::ptr::null_mut();
    }
    *s = EMPTY_POLLSET;
    out
}

unsafe fn sys_pollset_free(handle: u64) -> i64 {
    let pml4 = (*sched::current()).pml4;
    let pins;
    {
        let _g = POLLSET_LOCK.lock();
        let t = pollset_table();
        match pollset_lookup(t, handle, pml4) {
            Some(slot) => {
                pins = pollset_take_pins(&mut t.sets[slot]);
                POLLSET_LIVE.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
            }
            None => return EINVAL,
        }
    }
    for p in &pins {
        sched::fdtable::open_put(*p);
    }
    0
}

/// Invalidate every registered entry that names `fd` in `pml4`'s sets.
///
/// Called from native `close` and from the replacement half of `dup2`, the
/// only operations that can remove or replace a descriptor in a native
/// address space (`exec`/exit destroy the whole address space instead).  A
/// later wait reports `POLLNVAL` for the entry and never follows a reopened
/// descriptor that reused the number.  The pin is dropped here, so a closed
/// registered descriptor releases its pipe/socket/file promptly.
pub fn native_pollset_invalidate(pml4: u64, fd: i32) {
    // The common `close` has no registered sets (the shell/browser never use
    // them), so skip the table lock and the 4x64-entry scan entirely.
    if !any_pollset_live() {
        return;
    }
    let mut pins: [*mut sched::fdtable::OpenFile; NATIVE_POLLSET_SETS * NATIVE_POLLSET_FDS] =
        [core::ptr::null_mut(); NATIVE_POLLSET_SETS * NATIVE_POLLSET_FDS];
    let mut npins = 0usize;
    unsafe {
        {
            let _g = POLLSET_LOCK.lock();
            let t = pollset_table();
            for s in t.sets.iter_mut() {
                if !s.used || s.pml4 != pml4 {
                    continue;
                }
                let n = (s.n as usize).min(NATIVE_POLLSET_FDS);
                for i in 0..n {
                    if !s.stale[i] && s.fds[i] == fd && !s.opens[i].is_null() {
                        pins[npins] = s.opens[i];
                        npins += 1;
                        s.opens[i] = core::ptr::null_mut();
                        s.stale[i] = true;
                    }
                }
            }
        }
        for p in &pins[..npins] {
            sched::fdtable::open_put(*p);
        }
    }
}

/// Drop every registered poll set owned by an address space.  Called from
/// `user::destroy_address_space`, which covers both task exit and `exec`
/// (the old address space is destroyed after the new image is installed).
pub fn native_pollset_release_space(pml4: u64) {
    let mut pins: [*mut sched::fdtable::OpenFile; NATIVE_POLLSET_SETS * NATIVE_POLLSET_FDS] =
        [core::ptr::null_mut(); NATIVE_POLLSET_SETS * NATIVE_POLLSET_FDS];
    let mut npins = 0usize;
    unsafe {
        {
            let _g = POLLSET_LOCK.lock();
            let t = pollset_table();
            for i in 0..NATIVE_POLLSET_SETS {
                if t.sets[i].used && t.sets[i].pml4 == pml4 {
                    let p = pollset_take_pins(&mut t.sets[i]);
                    POLLSET_LIVE.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
                    for x in p {
                        if !x.is_null() {
                            pins[npins] = x;
                            npins += 1;
                        }
                    }
                }
            }
        }
        for p in &pins[..npins] {
            sched::fdtable::open_put(*p);
        }
    }
}
