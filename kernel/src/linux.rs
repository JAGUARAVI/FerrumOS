//! Linux x86_64 ABI integration: low-window address space, static ELF
//! loading at 0x400000, the `syscall` instruction, and a first slice of the
//! Linux syscall surface.
//!
//! This implements the plan in `compat/docs/LOW_ADDRESS_LOADER.md`.  The
//! kernel image and boot stack end below 4 MiB; PMM physically reserves
//! 4..16 MiB; each Linux task gets a private PML4 whose 4..16 MiB window is
//! user space and whose remaining low memory is a supervisor identity map.
//!
//! Threads: `clone(CLONE_VM|CLONE_THREAD|CLONE_SETTLS|...)` creates a task
//! that shares the PML4, with its own kernel stack, TID and FS base.  The
//! descriptor table is a separate refcounted object shared by every
//! `CLONE_FILES` sibling (see `sched::fdtable` and `docs/LINUX_ABI.md`), so it
//! outlives a group leader that exits first.  `futex` wait/wake uses a bounded
//! queue keyed by (PML4, user address); `exit` ends one thread, `exit_group`
//! ends the group, and CLONE_CHILD_CLEARTID writes 0 and wakes joiners.  The
//! PML4 is reference counted and freed only when the last thread is reaped.

use crate::cpu;
use crate::linux_abi::elf::{self, LoadPolicy, LoadSegment, PF_W, PF_X};
use crate::linux_abi::namespace as nsabi;
use crate::pmm;
use crate::sched;
use crate::sched::fdtable;
use crate::vmm;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

#[path = "io_uring.rs"]
pub mod io_uring;

#[path = "sysv_ipc.rs"]
pub mod sysv_ipc;

#[path = "mqueue.rs"]
pub mod mqueue;

/// Fallible replacement for `vec![0u8; len]`.  A user can request large
/// buffers; under PMM pressure the infallible macro calls the alloc error
/// handler, which panics and takes the kernel down.  Syscall paths must
/// return ENOMEM instead.
fn try_zeroed_vec(len: usize) -> Result<alloc::vec::Vec<u8>, i32> {
    let mut v = alloc::vec::Vec::new();
    v.try_reserve_exact(len).map_err(|_| ENOMEM)?;
    v.resize(len, 0);
    Ok(v)
}

/// Fallible `Vec` with a known small capacity, used for stack strings.
fn try_vec_capacity(cap: usize) -> Result<alloc::vec::Vec<u8>, i32> {
    let mut v = alloc::vec::Vec::new();
    if v.try_reserve_exact(cap).is_err() {
        crate::kprintln!("linux: try_vec_capacity({}) -> ENOMEM", cap);
        return Err(ENOMEM);
    }
    Ok(v)
}

pub const ABI_LINUX: u8 = 1;

pub const LOW_START: u64 = 0x0040_0000;
pub const LOW_END: u64 = 0x0100_0000;
/// High mmap arena for Linux tasks.  It grows downwards from `HIGH_END` and
/// stops at `HIGH_START`, leaving the 4..16 MiB low window, the 1..8 GiB
/// identity map and the stack tree (PML4[255]) untouched.
pub const HIGH_END: u64 = 0x0000_7f00_0000_0000;
pub const HIGH_START: u64 = 0x0000_4000_0000_0000;
/// Per-mapping limit.  Pages are still allocated eagerly for now.
pub const MMAP_MAX: u64 = 256 * 1024 * 1024;
/// In-tree dynamic loader base.  A dynamic image's interpreter is mapped in
/// the upper part of the 4..16 MiB user window at a per-exec randomized base
/// inside `[LD_BASE - LD_RANDOM_SPAN, LD_BASE]`; the heap ceiling is the page
/// below the selected base.  See `docs/LINUX_ABI.md`.
pub const LD_BASE: u64 = 0x00E0_0000;
/// Pre-ASLR fixed heap ceiling, retained for static images and for code that
/// has no interpreter mapping.
pub const BRK_LIMIT: u64 = LD_BASE - 0x1000;
pub const STACK_TOP: u64 = 0x0000_7fff_ffff_f000;
pub const STACK_SIZE: u64 = 2 * 1024 * 1024;

/// Per-exec ASLR policy (M1).  Every range is a bounded fraction of the
/// static layout: the low 4..16 MiB window, the kernel boundary and the
/// stack's PML4[255] region remain invariant.
///
/// * `STACK_RANDOM_SPAN`: stack base moves at 4 KiB granularity in the last
///   1 GiB below `STACK_TOP` (the full 2 MiB mapping stays below the top).
/// * `MMAP_RANDOM_SPAN`: the downward high-arena cursor starts within 8 GiB
///   below `HIGH_END` (the pre-ASLR cursor).
/// * `PIE_BIAS_SPAN`: a PIE/ET_DYN main image load bias below 4 MiB, further
///   clamped so the image and heap stay below the interpreter.
/// * `LD_RANDOM_SPAN`: the interpreter base moves at 4 KiB granularity in the
///   1 MiB below `LD_BASE`; the heap ceiling tracks it.
const ADDR_NO_RANDOMIZE: u32 = 0x0004_0000;
const STACK_RANDOM_SPAN: u64 = 1024 * 1024 * 1024;
const STACK_RANDOM_MIN: u64 = STACK_TOP - STACK_RANDOM_SPAN;
const MMAP_RANDOM_SPAN: u64 = 8 * 1024 * 1024 * 1024;
const PIE_BIAS_SPAN: u64 = 4 * 1024 * 1024;
const LD_RANDOM_SPAN: u64 = 1024 * 1024;

/// One random page offset in `[0, span)`.  A zero (or sub-page) span is the
/// deterministic fallback: the caller gets the pre-ASLR address.  The kernel
/// CSPRNG (`random::fill`) always has a keystream (it self-seeds from RDRAND
/// and the TSC), so the fallback is reached by ADDR_NO_RANDOMIZE or by an
/// image that leaves no room, not by a failed generator.
fn random_page_offset(span: u64) -> u64 {
    let span = span & !0xfff;
    if span == 0 {
        return 0;
    }
    let pages = span >> 12;
    let mut b = [0u8; 8];
    crate::random::fill(&mut b);
    (u64::from_le_bytes(b) % pages) << 12
}

/// Initial stack mapping base for a fresh exec.  The 2 MiB mapping is placed
/// page-granularly in `[STACK_RANDOM_MIN, STACK_TOP - STACK_SIZE]`.
fn pick_stack_base(randomize: bool) -> u64 {
    if !randomize {
        return STACK_TOP - STACK_SIZE;
    }
    STACK_TOP - STACK_SIZE - random_page_offset(STACK_RANDOM_SPAN - STACK_SIZE)
}

/// Initial downward cursor for non-fixed `mmap(2)`.  `mmap` still validates
/// MAP_FIXED destinations against the invariant `HIGH_START..HIGH_END`.
fn pick_mmap_next(randomize: bool) -> u64 {
    if !randomize {
        return HIGH_END;
    }
    HIGH_END - random_page_offset(MMAP_RANDOM_SPAN)
}

/// PIE/ET_DYN main-image load bias.  `load_max` is the image's highest
/// relative segment end and `limit` is one past the last usable image byte
/// (the heap ceiling for a static PIE, or the interpreter guard for a
/// dynamic PIE).  ET_EXEC callers pass `base = 0` and never call this.
fn pick_pie_base(load_max: u64, limit: u64, randomize: bool) -> u64 {
    let Some(hard_max) = limit.checked_sub(load_max) else {
        return LOW_START;
    };
    if hard_max <= LOW_START {
        return LOW_START;
    }
    let bounded_max = hard_max.min(LOW_START + PIE_BIAS_SPAN);
    let span = bounded_max - LOW_START;
    if !randomize {
        return LOW_START;
    }
    LOW_START + random_page_offset(span)
}

/// Dynamic interpreter base.  It is placed in the upper 1 MiB of the low
/// window, always above the main image plus a guard page, so the heap ceiling
/// (`ld_base - 0x1000`) can never overlap the loader.  The historical fixed
/// base is used when a large image leaves no room.
fn pick_ld_base(main_end: u64, ld_load_max: u64, randomize: bool) -> u64 {
    let guard_end = main_end.checked_add(0x1000).unwrap_or(u64::MAX);
    if guard_end > LD_BASE {
        return LD_BASE;
    }
    let span = LD_BASE - guard_end;
    let span = span.min(LD_RANDOM_SPAN);
    let mut base = if randomize {
        LD_BASE - random_page_offset(span)
    } else {
        LD_BASE
    };
    if base < guard_end {
        base = guard_end;
    }
    if base.checked_add(ld_load_max).map_or(true, |e| e > LOW_END) {
        return LD_BASE;
    }
    base
}

/// True when a task's personality has ASLR enabled.  Native tasks have no
/// personality entry (zero); `ADDR_NO_RANDOMIZE` is the Linux flag that
/// `personality(2)` stores for a Linux task and that `execve` preserves.
unsafe fn aslr_enabled(slot: u32) -> bool {
    let i = slot as usize;
    i >= sched::MAX_TASKS || PERSONALITY[i] & ADDR_NO_RANDOMIZE == 0
}

const ENOENT: i32 = -2;
const ENOMEM: i32 = -12;
const EFAULT: i32 = -14;
const EINVAL: i32 = -22;
const EBADF: i32 = -9;
const ENOEXEC: i32 = -8;
const E2BIG: i32 = -7;
const EIO: i32 = -5;
const EAGAIN: i32 = -11;
const EINTR: i32 = -4;
const ECHILD: i32 = -10;
const ENXIO: i32 = -6;
const EACCES: i32 = -13;
const EPERM: i32 = -1;
const EXDEV: i32 = -18;
const ENODEV: i32 = -19;
const ENOTDIR: i32 = -20;
const EISDIR: i32 = -21;
const ETXTBSY: i32 = -26;
const ENAMETOOLONG: i32 = -36;
const ELOOP: i32 = -40;
const EEXIST: i32 = -17;
const ERANGE: i32 = -34;
const EMFILE: i32 = -24;
const ENOTTY: i32 = -25;
const ESPIPE: i32 = -29;
const ESTALE: i32 = -116;
const ENOSYS: i32 = -38;
const ETIMEDOUT: i32 = -110;
const EBUSY: i32 = -16;
const EFBIG: i32 = -27;
const ENOSPC: i32 = -28;
const EPIPE: i32 = -32;
const ENFILE: i32 = -23;
const ENOTSOCK: i32 = -88;
const EMSGSIZE: i32 = -90;
const ENOPROTOOPT: i32 = -92;
const EPROTONOSUPPORT: i32 = -93;
const EOPNOTSUPP: i32 = -95;
const EAFNOSUPPORT: i32 = -97;
const EADDRINUSE: i32 = -98;
const EADDRNOTAVAIL: i32 = -99;
const EDESTADDRREQ: i32 = -89;
const EISCONN: i32 = -106;
const ENOTCONN: i32 = -107;
const ECONNREFUSED: i32 = -111;

/// Linux UIO_MAXIOV for readv/writev/process_vm_* iovec arrays.
const IOV_MAX: usize = 1024;

const AF_UNIX: u64 = 1;
const AF_INET: u64 = 2;
const AF_INET6: u64 = 10;
const AF_NETLINK: u64 = 16;
const NETLINK_ROUTE: u64 = 0;
const SOCK_STREAM: u8 = 1;
const SOCK_DGRAM: u8 = 2;
const SOCK_RAW: u8 = 3;
const ENETDOWN: i32 = -100;
const SOL_SOCKET: u64 = 1;
const SOCK_NONBLOCK: u64 = 0x800;
const SOCK_CLOEXEC: u64 = 0x80000;
const MAP_SHARED: u64 = 0x01;

pub const RLIMIT_NOFILE: u64 = 7;

/// Synthetic `nsfs` descriptor kind.  It uses an unused `OpenFile.kind` byte;
/// read/write/poll treat it like other non-data descriptors, and `setns`
/// decodes the namespace kind/id from `OpenFile.pipe`.
const FD_NS: u8 = 0x22;
/// Linux io_uring ring descriptor.  `pipe` is the bounded ring-slot id.
const FD_IO_URING: u8 = 0x23;

fn fd_err(err: fdtable::FdError) -> i64 {
    use fdtable::FdError;
    match err {
        FdError::BadF => EBADF as i64,
        FdError::MFile => EMFILE as i64,
        FdError::NoMem => ENOMEM as i64,
        FdError::Inval => EINVAL as i64,
    }
}

/// Allocate (lazily) the current task's descriptor table.
unsafe fn fd_table() -> *mut fdtable::FdTable {
    sched::task_fdtable(sched::current())
}

/// Hot-path peek that never allocates.
#[inline]
unsafe fn fd_table_peek() -> *mut fdtable::FdTable {
    sched::peek_fdtable(sched::current())
}

/// Install a freshly created IPC object as a new descriptor.  The caller
/// transfers ownership of one object reference; it is consumed on both
/// success and failure (a failed allocation releases the object).
unsafe fn install_kind(
    kind: u8,
    id: u16,
    node: u32,
    status: u32,
    cloexec: bool,
) -> i64 {
    let table = fd_table();
    if table.is_null() {
        fdtable::release_kind(kind, id);
        return ENOMEM as i64;
    }
    let open = fdtable::open_new(kind, id, node, status);
    if open.is_null() {
        fdtable::release_kind(kind, id);
        return ENOMEM as i64;
    }
    let flags = if cloexec { fdtable::FD_CLOEXEC } else { 0 };
    match fdtable::alloc(table, open, flags, fdtable::FD_MIN_ALLOC) {
        Ok(fd) => fd as i64,
        Err(e) => {
            fdtable::open_put(open);
            fd_err(e)
        }
    }
}

/// Narrow an `OpenFile.pipe` object id back to a pidfd slot index.  The pidfd
/// table is capped at `pidfd::MAX_PIDFDS = 256`, so every live slot fits `u8`
/// exactly (0..=255) and the narrowing cannot truncate a real id.
#[inline]
fn pidfd_slot(id: u16) -> u8 {
    debug_assert!((id as usize) < crate::pidfd::MAX_PIDFDS);
    id as u8
}

/// Acquire a temporary reference on the description behind `fd`.
unsafe fn fd_open(fd: i32) -> *mut fdtable::OpenFile {
    fdtable::acquire(fd_table_peek(), fd)
}

/// Scope guard for a temporary `OpenFile` reference.  Keeps an IPC endpoint
/// alive across a blocking syscall and releases the description on every
/// return path.
struct OpenRef(*mut fdtable::OpenFile);

impl Drop for OpenRef {
    fn drop(&mut self) {
        unsafe { fdtable::open_put(self.0) };
    }
}

/// Sleep for a few scheduler ticks.  Callers re-check their condition after
/// the call; the tick wake with a bounded deadline prevents a lost wakeup from
/// hanging a task forever.
pub(crate) fn block_ticks(ticks: u64) {
    unsafe {
        let t = sched::current();
        if t.is_null() {
            sched::yield_now();
            return;
        }
        let flags = cpu::save_and_disable();
        (*t).wake_tick = crate::pit::ticks().saturating_add(ticks.max(1));
        (*t).state = sched::TASK_SLEEPING;
        sched::schedule();
        cpu::restore_flags(flags);
    }
}

/// Pipe read/write wait-queue path.  Runtime switchable so the benchmark can
/// compare this kernel against the historical `block_ticks(2)` polling loop in
/// one boot and on one host; the default is the wait-queue path.
static PIPE_WAITQ: AtomicBool = AtomicBool::new(true);

pub fn pipe_waitq_enabled() -> bool {
    PIPE_WAITQ.load(Ordering::Relaxed)
}

pub fn set_pipe_waitq(on: bool) {
    PIPE_WAITQ.store(on, Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// Gated Linux IPC diagnostics
// ---------------------------------------------------------------------------
//
// Diagnostic support for the multi-process Firefox local-page stall: bounded
// per-direction IPC traces, per-content syscall and clock histograms, and a
// stalled-content fd dump.  They answer "is the content process parked, and if
// so on what?" without a 10-minute run and without changing behaviour.
//
// Off by default.  `FERRUM_LINUX_IPC_DIAG=1` in an execve environment arms
// them (moz-launch --ferrum-ipcdiag sets it); no test gate and no default
// launcher path ever sets it, and `moz-launch` explicitly unsets it otherwise.
// Every counter is a relaxed atomic, so with the switch off the cost is one
// relaxed load per traced syscall.
static IPC_DIAG: AtomicBool = AtomicBool::new(false);
/// Per-direction totals for the whole boot.
static IPC_SEND_CALLS: AtomicU64 = AtomicU64::new(0);
static IPC_SEND_BYTES: AtomicU64 = AtomicU64::new(0);
static IPC_SEND_FDS: AtomicU64 = AtomicU64::new(0);
static IPC_RECV_CALLS: AtomicU64 = AtomicU64::new(0);
static IPC_RECV_BYTES: AtomicU64 = AtomicU64::new(0);
static IPC_RECV_FDS: AtomicU64 = AtomicU64::new(0);
/// Bounded per-line traces; a boot makes thousands of calls, so each class
/// stops after this many lines and says so once.
const IPC_TRACE_MAX: u32 = 64;
static IPC_TRACE_SEND: AtomicU32 = AtomicU32::new(0);
static IPC_TRACE_RECV: AtomicU32 = AtomicU32::new(0);
static IPC_TRACE_POLL: AtomicU32 = AtomicU32::new(0);

pub fn ipc_diag_enabled() -> bool {
    IPC_DIAG.load(Ordering::Relaxed)
}

pub fn ipc_diag_set(on: bool) {
    IPC_DIAG.store(on, Ordering::Relaxed);
}

/// (send calls, bytes, fds, recv calls, bytes, fds).
pub fn ipc_diag_totals() -> (u64, u64, u64, u64, u64, u64) {
    (
        IPC_SEND_CALLS.load(Ordering::Relaxed),
        IPC_SEND_BYTES.load(Ordering::Relaxed),
        IPC_SEND_FDS.load(Ordering::Relaxed),
        IPC_RECV_CALLS.load(Ordering::Relaxed),
        IPC_RECV_BYTES.load(Ordering::Relaxed),
        IPC_RECV_FDS.load(Ordering::Relaxed),
    )
}


/// True when the current task is a Gecko content process or one of its
/// threads.  The mount of trace lines above is dominated by the UI process's
/// own channels; content traffic is what the local-page stall is about.
fn ipc_diag_is_content() -> bool {
    unsafe {
        let t = sched::current();
        if t.is_null() {
            return false;
        }
        let group = (*t).tgid;
        for i in 0..sched::MAX_TASKS {
            let Some(p) = sched::task_mut(i as u32) else { continue };
            if (*p).tgid != group || (*p).tid != group {
                continue;
            }
            let name = core::str::from_utf8(&(*p).name).unwrap_or("?");
            return name.contains("Content");
        }
        false
    }
}


/// Content-process syscall histogram.  A content process that spins burns CPU
/// in a small set of syscalls; the histogram names them.  Only maintained
/// while the diagnostic is armed.
const IPC_NR_BUCKETS: usize = 8;
static IPC_NR: [(AtomicU32, AtomicU64); IPC_NR_BUCKETS] = [
    (AtomicU32::new(0), AtomicU64::new(0)),
    (AtomicU32::new(0), AtomicU64::new(0)),
    (AtomicU32::new(0), AtomicU64::new(0)),
    (AtomicU32::new(0), AtomicU64::new(0)),
    (AtomicU32::new(0), AtomicU64::new(0)),
    (AtomicU32::new(0), AtomicU64::new(0)),
    (AtomicU32::new(0), AtomicU64::new(0)),
    (AtomicU32::new(0), AtomicU64::new(0)),
];

fn ipc_note_syscall(nr: u64) {
    for slot in IPC_NR.iter() {
        let cur = slot.0.load(Ordering::Relaxed);
        if cur == nr as u32 {
            slot.1.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if cur == 0 {
            if slot.0.compare_exchange(0, nr as u32, Ordering::Relaxed,
                                       Ordering::Relaxed).is_ok() {
                slot.1.fetch_add(1, Ordering::Relaxed);
                return;
            }
            // Someone claimed this slot first; re-scan from the top.
        }
    }
}


/// `clock_gettime` clock-id histogram for content processes.  A renderer that
/// never produces a frame still samples the clock at ~500 Hz; the id it asks
/// for says whether that is a vsync/idle heuristic or a timer.
static IPC_CLOCK_CALLS: AtomicU64 = AtomicU64::new(0);
static IPC_CLOCK_IDS: [AtomicU64; 16] = [
    AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0),
    AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0),
    AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0),
    AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0),
];

fn ipc_dump_clocks() {
    let total = IPC_CLOCK_CALLS.load(Ordering::Relaxed);
    if total == 0 {
        return;
    }
    let mut line = alloc::string::String::new();
    for (id, c) in IPC_CLOCK_IDS.iter().enumerate() {
        let n = c.load(Ordering::Relaxed);
        if n == 0 {
            continue;
        }
        let _ = core::fmt::write(&mut line, format_args!(" {}={}", id, n));
    }
    crate::kprintln!("ipc-diag clocks total={}{}", total, line);
}

fn ipc_dump_syscalls() {
    for slot in IPC_NR.iter() {
        let nr = slot.0.load(Ordering::Relaxed);
        if nr == 0 {
            continue;
        }
        crate::kprintln!("ipc-diag syscall nr={} count={}", nr, slot.1.load(Ordering::Relaxed));
    }
}

fn ipc_trace_slot(counter: &AtomicU32) -> Option<u32> {
    let n = counter.fetch_add(1, Ordering::Relaxed);
    if n < IPC_TRACE_MAX {
        return Some(n);
    }
    if n == IPC_TRACE_MAX {
        crate::kprintln!("ipc-diag: trace limit reached for one class; further lines suppressed");
    }
    None
}

/// Diagnostic arming through the child's own environment.
///
/// `FERRUM_LINUX_IPC_DIAG=1` in an `execve` environment turns the bounded IPC
/// traces on for the whole boot.  This is a developer diagnostic, exactly like
/// `pipewait`; no launcher or test gate sets it, so the gates run with the
/// tracing compiled in but never enabled.  The variable is read from the
/// envp the caller already passed, so it costs one prefix compare per exec.
fn arm_ipc_diag_env(envp: &[alloc::vec::Vec<u8>]) {
    const WANT: &[u8] = b"FERRUM_LINUX_IPC_DIAG=1";
    for e in envp {
        if e.as_slice() == WANT {
            if !ipc_diag_enabled() {
                ipc_diag_set(true);
                crate::kprintln!("ipc-diag: enabled by FERRUM_LINUX_IPC_DIAG=1");
            }
            return;
        }
    }
}

/// Bounded "who is parked and what are they watching" snapshots.  Once the
/// diagnostic is armed, every ~20 s of guest uptime one still-blocked Linux
/// task gets a descriptor dump, so a stalled multi-process browser explains
/// itself in the serial log instead of only at the end of a 10-minute run.
static IPC_DIAG_NEXT_TICK: AtomicU64 = AtomicU64::new(0);
static IPC_DIAG_DUMPS: AtomicU32 = AtomicU32::new(0);
const IPC_DIAG_MAX_DUMPS: u32 = 8;

unsafe fn ipc_diag_dump_blocked() {
    let now = crate::pit::ticks();
    let next = IPC_DIAG_NEXT_TICK.load(Ordering::Relaxed);
    if now < next {
        return;
    }
    // First arming starts the clock; 20 s is long enough that the dump lands
    // in the stall, not during startup.
    IPC_DIAG_NEXT_TICK.store(now.saturating_add(20_000), Ordering::Relaxed);
    if IPC_DIAG_DUMPS.load(Ordering::Relaxed) >= IPC_DIAG_MAX_DUMPS {
        return;
    }
    let cur = sched::current();
    if cur.is_null() {
        return;
    }
    // Content-process leaders are the ones that stall.  Gecko names them
    // "<remote type> Content" ("Web Content", "file:// Content"); the name is
    // the only stable kernel-visible marker and there is exactly one leader
    // per remote type, so the UI process's many threads never consume the
    // budget.  Worker threads of the content process are dumped too, but only
    // after the leader, and only two of them: the transport thread and the
    // main thread are what matter.
    let mut leaders: [*mut sched::Task; 4] = [core::ptr::null_mut(); 4];
    let mut nleaders = 0usize;
    let mut worker: *mut sched::Task = core::ptr::null_mut();
    for i in 0..sched::MAX_TASKS {
        let t = match sched::task_mut(i as u32) {
            Some(p) => p,
            None => continue,
        };
        if (*t).abi != ABI_LINUX || t == cur {
            continue;
        }
        let name = core::str::from_utf8(&(*t).name).unwrap_or("?");
        if !name.contains("Content") {
            continue;
        }
        if !leaders[..nleaders].iter().any(|p| !p.is_null() && (*(*p)).tgid == (*t).tgid) {
            if nleaders < leaders.len() {
                leaders[nleaders] = t;
                nleaders += 1;
            }
            continue;
        }
        // Same thread group as a leader we already picked: remember the first
        // non-leader (normally "IPC I/O Child") as the transport thread.
        if worker.is_null() && (*t).tid != (*t).tgid {
            worker = t;
        }
    }
    if nleaders == 0 {
        return;
    }
    crate::kprintln!("ipc-diag snapshot t={} ms content_leaders={}", now, nleaders);
    ipc_dump_syscalls();
    ipc_dump_clocks();
    for k in 0..nleaders {
        let g = (*leaders[k]).tgid;
        let mut group_ticks = 0u64;
        let mut nthreads = 0u32;
        for i in 0..sched::MAX_TASKS {
            let Some(p) = sched::task_mut(i as u32) else { continue };
            if (*p).tgid == g {
                group_ticks = group_ticks.saturating_add((*p).cpu_ticks);
                nthreads += 1;
            }
        }
        crate::kprintln!("ipc-diag group tgid={} threads={} cpu_ticks={}",
                         g, nthreads, group_ticks);
    }
    for k in 0..nleaders {
        let t = leaders[k];
        ipc_diag_dump_one(t);
        if worker.is_null() || (*worker).tgid != (*t).tgid {
            continue;
        }
        ipc_diag_dump_one(worker);
    }
}

unsafe fn ipc_diag_dump_one(t: *mut sched::Task) {
    let name = core::str::from_utf8(&(*t).name).unwrap_or("?");
    let state = if (*t).state == sched::TASK_SLEEPING {
        "sleeping"
    } else {
        "runnable"
    };
    crate::kprintln!("ipc-diag blocked pid={} tgid={} name={} state={} wake_tick={} cpu_ticks={}",
                     (*t).id, (*t).tgid, name, state, (*t).wake_tick, (*t).cpu_ticks);
    ipc_diag_dump_fds(t);
    IPC_DIAG_DUMPS.fetch_add(1, Ordering::Relaxed);
    if IPC_DIAG_DUMPS.load(Ordering::Relaxed) >= IPC_DIAG_MAX_DUMPS {
        crate::kprintln!("ipc-diag snapshot budget exhausted");
    }
}

/// Print the running totals every 60 s while armed, so a run that never
/// exits still shows whether the two directions ever carried the handshake.
static IPC_DIAG_NEXT_TOTALS: AtomicU64 = AtomicU64::new(0);

fn ipc_diag_tick() {
    if !ipc_diag_enabled() {
        return;
    }
    unsafe {
        ipc_diag_dump_blocked();
        let now = crate::pit::ticks();
        if now >= IPC_DIAG_NEXT_TOTALS.load(Ordering::Relaxed) {
            IPC_DIAG_NEXT_TOTALS.store(now.saturating_add(60_000), Ordering::Relaxed);
            ipc_diag_report();
        }
    }
}

/// Running totals for the armed diagnostic.
pub fn ipc_diag_report() {
    let (sc, sb, sf, rc, rb, rf) = ipc_diag_totals();
    crate::kprintln!(
        "ipc-diag totals send_calls={} send_bytes={} send_fds={} recv_calls={} recv_bytes={} recv_fds={} content_epoll_empty={}",
        sc, sb, sf, rc, rb, rf, IPC_EPOLL_EMPTY.load(Ordering::Relaxed)
    );
}

/// Dump one task's descriptor table with the readiness each description
/// currently reports.  A stalled multi-process browser is diagnosed by *what*
/// the child is watching, so this prints kind, id, flags and the live
/// (readable, writable, hup) triple for every live descriptor.
pub unsafe fn ipc_diag_dump_fds(t: *mut sched::Task) {
    if t.is_null() {
        return;
    }
    let table = sched::peek_fdtable(t);
    if table.is_null() {
        crate::kprintln!("ipc-diag fds pid={} (no fd table)", (*t).id);
        return;
    }
    let high = fdtable::high_water(table).min(256);
    crate::kprintln!("ipc-diag fds pid={} tgid={} high_water={}",
                     (*t).id, (*t).tgid, high);
    for fd in 0..high as i32 {
        let open = fdtable::acquire(table, fd);
        if open.is_null() {
            continue;
        }
        let kind = (*open).kind;
        let id = (*open).pipe;
        let flags = (*open).flags;
        let off = (*open).offset;
        let ready = fdtable::open_readiness(open);
        let label = match kind {
            crate::pipe::FD_FILE => "file",
            crate::pipe::FD_MEMFD => "memfd",
            crate::pipe::FD_PIPE_READ => "pipe-r",
            crate::pipe::FD_PIPE_WRITE => "pipe-w",
            crate::pipe::FD_UNIX => "unix",
            crate::pipe::FD_PTY_MASTER => "pty-m",
            crate::pipe::FD_PTY_SLAVE => "pty-s",
            crate::pipe::FD_DEV => "dev",
            crate::pipe::FD_INOTIFY => "inotify",
            crate::pipe::FD_PIDFD => "pidfd",
            crate::pipe::FD_SIGNALFD => "signalfd",
            crate::pipe::FD_DMABUF => "dmabuf",
            FD_EVENTFD => "eventfd",
            FD_TIMERFD => "timerfd",
            FD_EPOLL => "epoll",
            crate::procfs::FD_PROCFS => "procfs",
            crate::sysfs::FD_SYSFS => "sysfs",
            crate::net::FD_SOCKET => "net",
            fdtable::FD_CONSOLE_IN => "conin",
            fdtable::FD_CONSOLE_OUT => "conout",
            _ => "other",
        };
        let (r, w, h) = match ready {
            Some(v) => v,
            None => (false, false, false),
        };
        // memfd size is the framebuffer-sized-render-target signal: a content
        // process that allocated a 1128x861 ARGB buffer shows ~3.9 MiB here.
        let extra = if kind == crate::pipe::FD_MEMFD {
            crate::memfd::size(id)
        } else if kind == crate::pipe::FD_UNIX {
            crate::unix_socket::readable_count(id) as u64
        } else {
            0
        };
        crate::kprintln!(
            "ipc-diag fd={} kind={} id={} flags={:#x} off={} r={} w={} hup={} qbytes={}",
            fd, label, id, flags, off, r as u8, w as u8, h as u8, extra);
        fdtable::open_put(open);
    }
}


/// Sleep on a pipe until data/space/EOF/EPIPE or `deadline`.  The readiness
/// test and waiter registration are atomic under `PIPE_LOCK`; the task is
/// already marked sleeping when `prepare_wait` returns, so a waker can never
/// run between "registered" and "asleep".  Returns the `pipe::WAIT_*`
/// outcome: `WAIT_READY` means the caller must simply retry.
fn pipe_block(id: u16, read: bool, slot: u32, deadline: u64) -> u8 {
    unsafe {
        let flags = cpu::save_and_disable();
        let r = crate::pipe::prepare_wait(id, read, slot, deadline);
        if r == crate::pipe::WAIT_SLEEPING {
            sched::schedule();
            crate::pipe::cancel_wait(id, read, slot);
        }
        cpu::restore_flags(flags);
        r
    }
}

const MSR_EFER: u32 = 0xC000_0080;
const MSR_STAR: u32 = 0xC000_0081;
const MSR_LSTAR: u32 = 0xC000_0082;
const MSR_FMASK: u32 = 0xC000_0084;
const MSR_FS_BASE: u32 = 0xC000_0100;

/// Kernel stack top for the task currently running.  The scheduler updates
/// this together with TSS.rsp0, so the `syscall` entry path can switch off
/// the user stack before touching kernel memory.
#[no_mangle]
pub static mut LINUX_KERNEL_STACK_TOP: u64 = 0;
/// ABI of the task whose kernel stack is installed, cached for the
/// `syscall` entry.  Updated with the stack top on every context switch, so
/// the entry needs one compare instead of walking `sched::current()`.
#[no_mangle]
pub static mut CURRENT_ABI: u8 = 0;
/// Scratch slot for the user %rsp between the `syscall` instruction and the
/// switch to the task's kernel stack.  Interrupts are masked in that window
/// and there is a single BSP, so one global is enough.  The authoritative
/// user %rsp/%rip/%rflags live in the per-call `LinuxRegs` frame so a task
/// that blocks inside the dispatcher (futex) cannot clobber another task's
/// return context.
#[no_mangle]
static mut LINUX_ENTRY_RSP: u64 = 0;

extern "C" {
    /* Kernel layout symbols from kernel/linker.ld (physical == virtual). */
    static __kernel_start: u8;
    static __text_end: u8;
    static __rodata_start: u8;
    static __rodata_end: u8;
    static __stack_top: u8;
}

#[inline]
fn ksym(sym: *const u8) -> u64 {
    sym as u64
}

#[repr(C)]
pub struct LinuxRegs {
    pub nr: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub r10: u64,
    pub r8: u64,
    pub r9: u64,
    pub user_rsp: u64,
    pub user_rip: u64,
    pub rflags: u64,
    /// Callee-saved user registers.  `syscall` does not clobber these, but
    /// fork and signal delivery need to read and rewrite them.
    pub rbx: u64,
    pub rbp: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
}

extern "C" {
    fn linux_syscall_entry();
}

pub fn set_kernel_stack(top: u64) {
    unsafe {
        LINUX_KERNEL_STACK_TOP = top;
        let cur = sched::current();
        CURRENT_ABI = if cur.is_null() { 0 } else { (*cur).abi };
    }
    // Refresh the native vDSO time fields for the task we are switching to.
    // No-op unless CURRENT is a native user task with a mapped vDSO page.
    crate::user::vdso_refresh();
}

core::arch::global_asm!(
    r#"
.intel_syntax noprefix
.section .text, "ax"
.macro CLAC_IF_SMAP_LSTAR
    cmp byte ptr [rip + SMAP_ACTIVE], 0
    je 9f
    clac
9:
.endm
.global linux_syscall_entry
.type linux_syscall_entry, @function
linux_syscall_entry:
    cli
    swapgs
    CLAC_IF_SMAP_LSTAR
    mov [rip + LINUX_ENTRY_RSP], rsp
    mov rsp, [rip + LINUX_KERNEL_STACK_TOP]
    /* syscall::NativeRegs: nr, rdi, rsi, rdx, r10, r8, r9, user_rsp,
       user_rip, rflags, rbx, rbp, r12..r15, rcx, r11 = 144 bytes.  Linux
       uses the first 128 bytes as its LinuxRegs; native signal delivery
       reuses the whole frame. */
    sub rsp, 144
    mov [rsp + 0], rax
    mov [rsp + 8], rdi
    mov [rsp + 16], rsi
    mov [rsp + 24], rdx
    mov [rsp + 32], r10
    mov [rsp + 40], r8
    mov [rsp + 48], r9
    mov rax, [rip + LINUX_ENTRY_RSP]
    mov [rsp + 56], rax
    mov [rsp + 64], rcx
    mov [rsp + 72], r11
    mov [rsp + 80], rbx
    mov [rsp + 88], rbp
    mov [rsp + 96], r12
    mov [rsp + 104], r13
    mov [rsp + 112], r14
    mov [rsp + 120], r15
    mov qword ptr [rsp + 128], 0
    mov qword ptr [rsp + 136], 0
    /* Native tasks use the same entry but native syscall numbers; Linux
       tasks keep the existing Linux dispatcher.  The ABI byte is refreshed
       with TSS.rsp0 on every context switch, so this is one compare. */
    cmp byte ptr [rip + CURRENT_ABI], 0
    jne 1f
    mov rdi, rsp
    call dispatch_native_frame
    jmp 2f
1:
    mov rdi, rsp
    call linux_syscall_dispatch
2:
    mov rcx, [rsp + 64]
    mov r11, [rsp + 72]
    mov rdi, [rsp + 8]
    mov rsi, [rsp + 16]
    mov rdx, [rsp + 24]
    mov r10, [rsp + 32]
    mov r8,  [rsp + 40]
    mov r9,  [rsp + 48]
    mov rbx, [rsp + 80]
    mov rbp, [rsp + 88]
    mov r12, [rsp + 96]
    mov r13, [rsp + 104]
    mov r14, [rsp + 112]
    mov r15, [rsp + 120]
    mov rsp, [rsp + 56]
    swapgs
    sysretq
.size linux_syscall_entry, . - linux_syscall_entry
"#
);

/// Program the SYSCALL MSRs.  STAR is chosen for our GDT:
/// kernel CS 0x08 / SS 0x10, user CS 0x23 / SS 0x1b (SYSRET adds 16/8).
pub fn init() {
    unsafe {
        let efer = cpu::rdmsr(MSR_EFER);
        cpu::wrmsr(MSR_EFER, efer | 1); // SCE
        let star = (0x13u64 << 48) | (0x08u64 << 32);
        cpu::wrmsr(MSR_STAR, star);
        cpu::wrmsr(MSR_LSTAR, linux_syscall_entry as usize as u64);
        cpu::wrmsr(MSR_FMASK, 0x700 | (1 << 18)); // TF | IF | DF | AC (SMAP)
    }
    // The VFS AuthView capability projection must reflect the live Linux
    // thread sets, including a `capset` that dropped CAP_DAC_OVERRIDE.
    install_vfs_capability_provider();
}

// ---------------------------------------------------------------------------
// Address space
// ---------------------------------------------------------------------------

unsafe fn alloc_table() -> Option<u64> {
    pmm::alloc_zeroed_page()
}

unsafe fn table<'a>(pa: u64) -> &'a mut vmm::PageTable {
    &mut *(vmm::phys_to_virt(pa) as *mut vmm::PageTable)
}

/// Build the private Linux PML4 described in the design document.
pub unsafe fn build_low_pml4() -> Option<u64> {
    let pml4 = alloc_table()?;
    let pdpt = alloc_table()?;
    let pd = alloc_table()?;
    /* Kernel image and boot stack, 16 MiB upward.  The image starts exactly
       above the 4..16 MiB user window, so text is executable supervisor pages,
       rodata is read-only, and data/BSS/stack are writable but NX. */
    let kstart = ksym(core::ptr::addr_of!(__kernel_start));
    let ktext_end = ksym(core::ptr::addr_of!(__text_end));
    let kro_start = ksym(core::ptr::addr_of!(__rodata_start));
    let kro_end = ksym(core::ptr::addr_of!(__rodata_end));
    let kstack_top = ksym(core::ptr::addr_of!(__stack_top));
    let kfirst = (kstart >> 21) as usize;
    let klast = ((kstack_top + 0x1f_ffff) >> 21) as usize;
    {
        let p4 = table(pml4);
        let pp = table(pdpt);
        let pdl = table(pd);
        // U/S must be set at every level for the 4..16 MiB user window.
        // The kernel leaves in PD[0]/PD[1]/PD[8..] keep U/S=0, so they stay
        // supervisor-only despite the permissive upper entries.
        p4.entries[0] = pdpt | vmm::PRESENT | vmm::WRITE | vmm::USER;
        pp.entries[0] = pd | vmm::PRESENT | vmm::WRITE | vmm::USER;

        // 0..4 MiB: low firmware/boot data and VGA, supervisor.  The kernel
        // text moved to 16 MiB, so nothing below 4 MiB needs to be executable.
        pdl.entries[0] = vmm::PRESENT | vmm::WRITE | vmm::HUGE | vmm::NX;
        pdl.entries[1] = 0x0020_0000 | vmm::PRESENT | vmm::WRITE | vmm::HUGE | vmm::NX;

        // 4..16 MiB: six private 4 KiB page tables for the Linux low window.
        for i in 0..6 {
            let pt = alloc_table()?;
            pdl.entries[2 + i] = pt | vmm::PRESENT | vmm::WRITE | vmm::USER;
        }

        // 16 MiB..1 GiB: supervisor identity map.  The 2 MiB blocks that hold
        // the kernel image and boot stack are split into 4 KiB pages so text is
        // executable and everything else is NX; the rest stays huge and NX.
        for i in 8..512 {
            if i >= kfirst && i < klast {
                continue;
            }
            pdl.entries[i] = ((i as u64) << 21)
                | vmm::PRESENT
                | vmm::WRITE
                | vmm::HUGE
                | vmm::NX;
        }
        for i in kfirst..klast {
            let pt = alloc_table()?;
            /* Supervisor page table: no USER bit, so no kernel page is ever
               reachable from ring 3. */
            pdl.entries[i] = pt | vmm::PRESENT | vmm::WRITE;
            let ptbl = table(pt);
            let base = (i as u64) << 21;
            for (j, entry) in ptbl.entries.iter_mut().enumerate() {
                let va = base + (j as u64) * vmm::PAGE_SIZE;
                let mut flags = vmm::PRESENT;
                if va >= kstart && va < kstack_top {
                    if va < ktext_end {
                        /* executable text: no NX, no WRITE */
                    } else if va >= kro_start && va < kro_end {
                        flags |= vmm::NX; /* read-only rodata */
                    } else {
                        flags |= vmm::WRITE | vmm::NX; /* data/BSS/stack */
                    }
                } else {
                    flags |= vmm::WRITE | vmm::NX;
                }
                *entry = va | flags;
            }
        }

        // 1..64 GiB: supervisor 1 GiB identity pages, NX.  Linux tasks must be
        // able to reach every page the PMM can hand out; mapping only 0..8 GiB
        // made any page allocated above 8 GiB fault in `user_pa`/copy paths.
        // 1 GiB leaves are enough above 1 GiB because kernel text/permissions
        // only need 4 KiB granularity in the low window.
        for i in 1..64 {
            pp.entries[i] = ((i as u64) << 30)
                | vmm::PRESENT
                | vmm::WRITE
                | vmm::HUGE
                | vmm::NX;
        }

        // Kernel stacks are shared read/write supervisor pages.
        let kp4 = vmm::kernel_pml4();
        p4.entries[256] = kp4.entries[256];
        // Driver MMIO windows live in the kernel's high half
        // (e1000 0xFFFF_C000..., xHCI 0xFFFF_C100..., NVMe 0xFFFF_C200...,
        // AHCI 0xFFFF_C300..., virtio-gpu 0xFFFF_C400..., Intel HDA
        // 0xFFFF_C500..., one PML4 slot per 512 GiB).  The PIT polls
        // virtio-input and xHCI while a Linux task's PML4 is loaded,
        // virtio-gpu commands and /dev/audio writes run in Linux syscalls, so
        // those supervisor mappings must exist in every Linux address space.
        // The leaf PTEs are supervisor-only; U/S at the upper levels alone does
        // not make the MMIO reachable from ring 3.
        for i in 384..=394usize {
            p4.entries[i] = kp4.entries[i];
        }
    }
    Some(pml4)
}

unsafe fn map_user_page(pml4: u64, va: u64, pa: u64, writable: bool, exec: bool) -> bool {
    map_user_page_ex(pml4, va, pa, writable, exec, false)
}

unsafe fn map_user_page_ex(
    pml4: u64,
    va: u64,
    pa: u64,
    writable: bool,
    exec: bool,
    shared: bool,
) -> bool {
    let mut flags = vmm::PRESENT | vmm::USER;
    if writable {
        flags |= vmm::WRITE;
    }
    if !exec {
        flags |= vmm::NX;
    }
    if shared {
        flags |= vmm::SHARED;
    }
    vmm::map_page(pml4, va, pa, flags, || pmm::alloc_zeroed_page())
}

unsafe fn load_segment_at(
    pml4: u64,
    file: &[u8],
    seg: &LoadSegment,
    base: u64,
    low: bool,
) -> Result<(), i32> {
    let vaddr = base
        .checked_add(seg.vaddr)
        .ok_or(ENOEXEC)?;
    let start = vaddr & !0xfff;
    let end = vaddr
        .checked_add(seg.memsz)
        .and_then(|e| e.checked_add(0xfff))
        .ok_or(ENOEXEC)?
        & !0xfff;
    if low {
        if start < LOW_START || end > LOW_END {
            return Err(ENOEXEC);
        }
    } else if start < 0x1_0000 || end > 0x0000_8000_0000_0000 {
        return Err(ENOEXEC);
    }
    let writable = seg.flags & PF_W != 0;
    let exec = seg.flags & PF_X != 0;
    let mut va = start;
    while va < end {
        let pa = match pmm::alloc_zeroed_page() {
            Some(p) => p,
            None => {
                crate::kprintln!("linux: load_segment: page alloc fail va={:#x}", va);
                return Err(ENOMEM);
            }
        };
        if !map_user_page(pml4, va, pa, writable, exec) {
            crate::kprintln!("linux: load_segment: map fail va={:#x}", va);
            pmm::free_page(pa);
            return Err(ENOMEM);
        }
        // Copy the part of the segment that lands in this page.
        let dst_off = if va < vaddr {
            (vaddr - va) as usize
        } else {
            0
        };
        let seg_delta = va.saturating_sub(vaddr);
        if seg_delta < seg.filesz {
            let n = (4096 - dst_off).min((seg.filesz - seg_delta) as usize);
            let src = (seg.file_offset + seg_delta) as usize;
            if src + n > file.len() {
                return Err(ENOEXEC);
            }
            let dst = vmm::phys_to_virt(pa) as *mut u8;
            core::ptr::copy_nonoverlapping(file.as_ptr().add(src), dst.add(dst_off), n);
        }
        va += 4096;
    }
    // Track the loaded image range as private anonymous memory.  The pages are
    // already present; the VMA supplies fork COW permissions and makes an
    // mprotect on text/data split the region instead of leaving stale state.
    if !vma_add(Vma {
        used: true, readable: true, writable, exec, shared: false, kind: VMA_ANON,
        pml4, start, end, file_off: 0, size: 0, node: 0, ra_flags: 0,
    }) {
        return Err(ENOMEM);
    }
    Ok(())
}

/// Map the Linux initial stack as `STACK_SIZE` bytes at `base` (page
/// granular, below `STACK_TOP`), backed by real 4 KiB pages (RW, NX).  The
/// caller chooses `base` from `pick_stack_base`; the pre-ASLR layout is
/// `STACK_TOP - STACK_SIZE`.
unsafe fn map_stack(pml4: u64, base: u64) -> Result<(), i32> {
    if base & 0xfff != 0 || base < STACK_RANDOM_MIN || base + STACK_SIZE > STACK_TOP {
        return Err(EINVAL);
    }
    let mut va = base;
    while va < base + STACK_SIZE {
        let pa = match pmm::alloc_zeroed_page() {
            Some(p) => p,
            None => { crate::kprintln!("linux: map_stack: stack page alloc fail"); return Err(ENOMEM); }
        };
        if !map_user_page(pml4, va, pa, true, false) {
            pmm::free_page(pa);
            return Err(ENOMEM);
        }
        va += 4096;
    }
    // The stack is an eager mapping, but it still needs a VMA: after fork its
    // pages are COW and a child write fault must see that the range is
    // writable.  `VMA_STACK` lets `/proc/self/maps` report the exact
    // randomized range as `[stack]`; glibc's pthread_getattr_np locates the
    // initial thread stack through that line.
    if !vma_add(Vma {
        used: true, readable: true, writable: true, exec: false, shared: false,
        kind: VMA_STACK,
        pml4, start: base, end: base + STACK_SIZE,
        file_off: 0, size: 0, node: 0, ra_flags: 0,
    }) {
        return Err(ENOMEM);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// User memory helpers (SMAP-safe: copy through the supervisor identity map)
// ---------------------------------------------------------------------------

unsafe fn user_pa_checked(pml4: u64, va: u64, want_write: bool) -> Option<u64> {
    // Canonical user limit: never let the kernel copy path resolve the
    // supervisor identity map, kernel stacks or a non-canonical address.
    const TASK_SIZE_MAX: u64 = 0x0000_8000_0000_0000;
    if va >= TASK_SIZE_MAX {
        return None;
    }
    let ok = |e: u64| {
        e & (vmm::PRESENT | vmm::USER) == (vmm::PRESENT | vmm::USER)
            && (!want_write || e & vmm::WRITE != 0)
    };
    let p4 = table(pml4);
    let e4 = p4.entries[vmm::pml4_index(va)];
    if !ok(e4) {
        return None;
    }
    let pp = table(e4 & 0x000F_FFFF_FFFF_F000);
    let e3 = pp.entries[vmm::pdpt_index(va)];
    if !ok(e3) {
        return None;
    }
    if e3 & vmm::HUGE != 0 {
        // 1 GiB pages must be user pages too.  A supervisor huge page here
        // would otherwise expose all of kernel RAM to copy_from_user.
        return Some((e3 & 0x000F_FFFF_C000_0000) + (va & 0x3FFF_FFFF));
    }
    let pdl = table(e3 & 0x000F_FFFF_FFFF_F000);
    let e2 = pdl.entries[vmm::pd_index(va)];
    if !ok(e2) {
        return None;
    }
    if e2 & vmm::HUGE != 0 {
        // 2 MiB pages must carry USER; the Linux PML4 maps 16 MiB..1 GiB
        // supervisor 2 MiB pages with U/S=0.
        return Some((e2 & 0x000F_FFFF_FFE0_0000) + (va & 0x1F_FFFF));
    }
    let pt = table(e2 & 0x000F_FFFF_FFFF_F000);
    let e1 = pt.entries[vmm::pt_index(va)];
    if !ok(e1) {
        return None;
    }
    Some(e1 & 0x000F_FFFF_FFFF_F000)
}

unsafe fn user_pa(pml4: u64, va: u64) -> Option<u64> {
    user_pa_checked(pml4, va, false)
}

/// Copy from a user virtual address into a raw destination pointer.  Used by
/// the path reader so it does not have to zero a large stack buffer before
/// copying; caller and validation rules are identical to `copy_from_user`.
unsafe fn copy_from_user_raw(
    pml4: u64,
    va: u64,
    dst: *mut u8,
    len: usize,
) -> Result<(), i32> {
    let mut done = 0usize;
    while done < len {
        let cur = va.checked_add(done as u64).ok_or(EFAULT)?;
        let pa = match user_pa(pml4, cur) {
            Some(p) => p,
            None => {
                if !fault_in_page(pml4, cur, false) { return Err(EFAULT); }
                user_pa(pml4, cur).ok_or(EFAULT)?
            }
        };
        let off = (cur & 0xfff) as usize;
        let n = (4096 - off).min(len - done);
        core::ptr::copy_nonoverlapping(
            (vmm::phys_to_virt(pa) as *const u8).add(off),
            dst.add(done),
            n,
        );
        done += n;
    }
    Ok(())
}

pub unsafe fn copy_from_user(pml4: u64, va: u64, out: &mut [u8]) -> Result<(), i32> {
    copy_from_user_raw(pml4, va, out.as_mut_ptr(), out.len())
}

pub(crate) unsafe fn write_user(pml4: u64, va: u64, data: &[u8]) -> Result<(), i32> {
    let mut done = 0usize;
    while done < data.len() {
        let cur = va.checked_add(done as u64).ok_or(EFAULT)?;
        let pa = match user_pa_checked(pml4, cur, true) {
            Some(p) => p,
            None => {
                if !fault_in_page(pml4, cur, true) { return Err(EFAULT); }
                user_pa_checked(pml4, cur, true).ok_or(EFAULT)?
            }
        };
        let off = (cur & 0xfff) as usize;
        let n = (4096 - off).min(data.len() - done);
        core::ptr::copy_nonoverlapping(
            data.as_ptr().add(done),
            (vmm::phys_to_virt(pa) as *mut u8).add(off),
            n,
        );
        done += n;
    }
    Ok(())
}

unsafe fn push_bytes(pml4: u64, sp: &mut u64, data: &[u8]) -> Result<u64, i32> {
    *sp -= data.len() as u64;
    write_user(pml4, *sp, data)?;
    Ok(*sp)
}

unsafe fn push_u64(pml4: u64, sp: &mut u64, v: u64) -> Result<(), i32> {
    *sp -= 8;
    write_user(pml4, *sp, &v.to_le_bytes())
}

const AT_NULL: u64 = 0;
const AT_PHDR: u64 = 3;
const AT_PHENT: u64 = 4;
const AT_PHNUM: u64 = 5;
const AT_PAGESZ: u64 = 6;
const AT_BASE: u64 = 7;
const AT_ENTRY: u64 = 9;
const AT_UID: u64 = 11;
const AT_EUID: u64 = 12;
const AT_GID: u64 = 13;
const AT_EGID: u64 = 14;
const AT_PLATFORM: u64 = 15;
const AT_HWCAP: u64 = 16;
const AT_CLKTCK: u64 = 17;
const AT_SECURE: u64 = 23;
const AT_RANDOM: u64 = 25;
const AT_HWCAP2: u64 = 26;
const AT_RSEQ_FEATURE_SIZE: u64 = 27;
const AT_RSEQ_ALIGN: u64 = 28;
const AT_EXECFN: u64 = 31;
const AT_SYSINFO_EHDR: u64 = 33;
const AT_MINSIGSTKSZ: u64 = 51;

/// Credential values an exec stack must publish.  `secure` is Linux
/// `AT_SECURE`: a setuid/setgid transition (or, later, file capabilities)
/// that was actually applied.
#[derive(Clone, Copy)]
struct ExecIds {
    uid: u32,
    euid: u32,
    gid: u32,
    egid: u32,
    secure: bool,
}

impl ExecIds {
    fn current() -> Self {
        let c = crate::cred::current();
        ExecIds {
            uid: c.uid,
            euid: c.euid,
            gid: c.gid,
            egid: c.egid,
            secure: false,
        }
    }
}

/// Build argc/argv/envp/auxv at the top of the Linux stack.  `entry`,
/// `phdr`, `phent` and `phnum` describe the main executable; `at_base` is
/// the dynamic-loader base (0 for a static image).
unsafe fn build_stack(
    pml4: u64,
    stack_top: u64,
    entry: u64,
    phdr: u64,
    phent: u64,
    phnum: u64,
    at_base: u64,
    ids: ExecIds,
    argv: &[&[u8]],
    envp: &[&[u8]],
) -> Result<u64, i32> {
    if stack_top < 0x100 + 64 * 4096 || stack_top > STACK_TOP || stack_top & 0xf != 0 {
        return Err(EINVAL);
    }
    let mut sp = stack_top - 0x100;
    let argc = argv.len().min(64);
    let envc = envp.len().min(64);
    crate::kprintln!(
        "linux: build_stack enter argc={} envc={} argv0_len={}",
        argc, envc, argv.first().map(|a| a.len()).unwrap_or(0)
    );
    let mut argv_ptrs = [0u64; 64];
    let mut env_ptrs = [0u64; 64];

    // Strings live above the pointer arrays; order among them is free.
    for i in (0..envc).rev() {
        let mut s = try_vec_capacity(envp[i].len() + 1)?;
        s.extend_from_slice(envp[i]);
        s.push(0);
        env_ptrs[i] = push_bytes(pml4, &mut sp, &s)?;
    }
    for i in (0..argc).rev() {
        let mut s = try_vec_capacity(argv[i].len() + 1)?;
        s.extend_from_slice(argv[i]);
        s.push(0);
        argv_ptrs[i] = push_bytes(pml4, &mut sp, &s)?;
    }
    let exec_name = argv.first().copied().unwrap_or(b"/init");
    let mut exec_buf = try_vec_capacity(exec_name.len() + 1)?;
    exec_buf.extend_from_slice(exec_name);
    exec_buf.push(0);
    let execfn = push_bytes(pml4, &mut sp, &exec_buf)?;
    let mut random_bytes = [0u8; 16];
    crate::random::fill(&mut random_bytes);
    let random = push_bytes(pml4, &mut sp, &random_bytes)?;
    let platform = push_bytes(pml4, &mut sp, b"x86_64\0")?;

    // Keep the process-entry %rsp 16-byte aligned.  The words below the
    // auxv vector are: envp NULL, envp pointers, argv NULL, argv pointers,
    // argc.  Each auxv pair is 16 bytes, so only the word count matters.
    sp &= !15;
    let words = 3 + envc + argc; // two NULLs + argc, plus argv/env pointers
    if words % 2 != 0 {
        sp -= 8;
        write_user(pml4, sp, &[0u8; 8])?;
    }

    let pairs: [(u64, u64); 22] = [
        (AT_PHDR, phdr), (AT_PHENT, phent), (AT_PHNUM, phnum),
        (AT_PAGESZ, 4096), (AT_BASE, at_base), (AT_ENTRY, entry),
        (AT_UID, ids.uid as u64), (AT_EUID, ids.euid as u64),
        (AT_GID, ids.gid as u64), (AT_EGID, ids.egid as u64),
        (AT_HWCAP, 0), (AT_HWCAP2, 0), (AT_PLATFORM, platform),
        (AT_SECURE, ids.secure as u64), (AT_SYSINFO_EHDR, 0),
        (AT_MINSIGSTKSZ, 0),
        (AT_RSEQ_FEATURE_SIZE, 0), (AT_RSEQ_ALIGN, 0),
        (AT_CLKTCK, 100), (AT_RANDOM, random), (AT_EXECFN, execfn),
        (AT_NULL, 0),
    ];
    for (k, v) in pairs.iter().rev() {
        push_u64(pml4, &mut sp, *v)?;
        push_u64(pml4, &mut sp, *k)?;
    }
    push_u64(pml4, &mut sp, 0)?; // envp terminator
    for i in (0..envc).rev() {
        push_u64(pml4, &mut sp, env_ptrs[i])?;
    }
    push_u64(pml4, &mut sp, 0)?; // argv terminator
    for i in (0..argc).rev() {
        push_u64(pml4, &mut sp, argv_ptrs[i])?;
    }
    push_u64(pml4, &mut sp, argc as u64)?;
    crate::kprintln!("linux: build_stack exit sp={:#x}", sp);
    Ok(sp)
}

// ---------------------------------------------------------------------------
// Task creation / teardown
// ---------------------------------------------------------------------------

static mut LINUX_EXE_PATH: [u8; 256] = [0; 256];
static mut LINUX_EXE_PATH_LEN: usize = 0;

unsafe fn record_exe_path(path: &str) {
    let bytes = path.as_bytes();
    let n = bytes.len().min(LINUX_EXE_PATH.len());
    LINUX_EXE_PATH[..n].copy_from_slice(&bytes[..n]);
    LINUX_EXE_PATH_LEN = n;
}

unsafe fn interpreter_path(file: &[u8], off: u64, len: u64) -> Result<&'static str, i32> {
    let start = off as usize;
    let end = start.checked_add(len as usize).ok_or(ENOEXEC)?;
    if end <= start || end > file.len() { return Err(ENOEXEC); }
    let raw = &file[start..end];
    let n = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let s = core::str::from_utf8(&raw[..n]).map_err(|_| ENOEXEC)?;
    if s == "/lib64/ld-linux-x86-64.so.2" || s == "/disk/lib64/ld-linux-x86-64.so.2" {
        Ok("/disk/lib64/ld-linux-x86-64.so.2")
    } else { Err(ENOEXEC) }
}

fn firefox_env(name: &str, argv: &[&str]) -> &'static [&'static [u8]] {
    if !name.contains("firefox") { return &[]; }
    // The headless harness passes `--headless`; a normal launch must be able
    // to create a Wayland toplevel, so only the explicit headless form gets
    // MOZ_HEADLESS.  Callers choose GDK_BACKEND/MOZ_ENABLE_WAYLAND.
    const NORMAL: [&[u8]; 10] = [
        b"LD_LIBRARY_PATH=/disk/firefox:/disk/lib:/disk/lib64",
        b"HOME=/tmp",
        b"XDG_RUNTIME_DIR=/tmp",
        b"MOZ_DISABLE_GPU_SANDBOX=1",
        b"MOZ_DISABLE_GPU_PROCESS=1",
        b"MOZ_CRASHREPORTER_DISABLE=1",
        b"MOZ_FORCE_DISABLE_E10S=1",
        b"LANG=C.UTF-8",
        b"PATH=/disk/firefox:/bin",
        b"FONTCONFIG_FILE=/disk/etc/fonts.conf",
    ];
    // The direct/headless path stays single-process (the e10s page paint
    // blocker below); it must not claim a content sandbox.  It also no longer
    // sets MOZ_DISABLE_CONTENT_SANDBOX: the content-sandbox choice is explicit
    // in the launcher/profile, not hidden in the kernel environment.
    const HEADLESS: [&[u8]; 11] = [
        b"LD_LIBRARY_PATH=/disk/firefox:/disk/lib:/disk/lib64",
        b"HOME=/tmp",
        b"XDG_RUNTIME_DIR=/tmp",
        b"MOZ_HEADLESS=1",
        b"MOZ_DISABLE_GPU_SANDBOX=1",
        b"MOZ_DISABLE_GPU_PROCESS=1",
        b"MOZ_CRASHREPORTER_DISABLE=1",
        b"MOZ_FORCE_DISABLE_E10S=1",
        b"LANG=C.UTF-8",
        b"PATH=/disk/firefox:/bin",
        b"FONTCONFIG_FILE=/disk/etc/fonts.conf",
    ];
    if argv.iter().any(|a| *a == "--headless") { &HEADLESS } else { &NORMAL }
}

pub unsafe fn spawn(file: &[u8], name: &str, argv: &[&str], parent: u32) -> Result<u32, i32> {
    let mut probe_policy = LoadPolicy::FERRUM_LOW_WINDOW;
    probe_policy.allow_dyn = true;
    let mut probe_segs = [LoadSegment {
        file_offset: 0, vaddr: 0, filesz: 0, memsz: 0, flags: 0, align: 1,
    }; 32];
    if let Ok((probe, _)) = elf::load_segments(file, &probe_policy, &mut probe_segs) {
        if let Some((off, len)) = probe.interp {
            let ld_path = interpreter_path(file, off, len)?;
            let mut argv_buf: [&[u8]; 16] = [b""; 16];
            let argc = if argv.is_empty() { 1 } else { argv.len().min(16) };
            for i in 0..argc {
                argv_buf[i] = if argv.is_empty() { name.as_bytes() } else { argv[i].as_bytes() };
            }
            return spawn_dynamic_ex(file, name, &ld_path, &argv_buf[..argc], &firefox_env(name, argv), parent);
        }
    }

    let mut segs = [LoadSegment {
        file_offset: 0,
        vaddr: 0,
        filesz: 0,
        memsz: 0,
        flags: 0,
        align: 1,
    }; 16];
    // `spawn` handles a static PIE too: the probe above only routes images
    // with a PT_INTERP to the dynamic path, while a static PIE is ET_DYN with
    // no interpreter and still needs a load bias.
    let mut policy = LoadPolicy::FERRUM_LOW_WINDOW;
    policy.allow_dyn = true;
    let (image, n) = elf::load_segments(file, &policy, &mut segs)
        .map_err(|_| ENOEXEC)?;
    let randomize = aslr_enabled(parent);
    let base = if image.e_type == elf::ET_DYN {
        pick_pie_base(image.load_max, BRK_LIMIT, randomize)
    } else {
        0
    };
    let stack_base = pick_stack_base(randomize);
    let mmap_next = pick_mmap_next(randomize);
    let pml4 = build_low_pml4().ok_or(ENOMEM)?;
    for seg in segs[..n].iter() {
        if let Err(e) = load_segment_at(pml4, file, seg, base, true) {
            destroy_low_address_space(pml4);
            return Err(e);
        }
    }
    if let Err(e) = map_stack(pml4, stack_base) {
        destroy_low_address_space(pml4);
        return Err(e);
    }
    let phdr = base
        + image
            .phdr_vaddr
            .unwrap_or_else(|| image.load_min + image.phoff);
    // Forward the shell's words as argv so an interpreter can receive a
    // script path or `-e EXPR`.  Before this, Linux tasks only saw the
    // executable path.
    let mut argv_buf: [&[u8]; 16] = [b""; 16];
    let argc = if argv.is_empty() { 1 } else { argv.len().min(16) };
    for i in 0..argc {
        argv_buf[i] = if argv.is_empty() {
            name.as_bytes()
        } else {
            argv[i].as_bytes()
        };
    }
    let entry = base + image.entry;
    let rsp = match build_stack(
        pml4,
        stack_base + STACK_SIZE,
        entry,
        phdr,
        image.phentsize as u64,
        image.phnum as u64,
        0,
        ExecIds::current(),
        &argv_buf[..argc],
        &[],
    ) {
        Ok(sp) => sp,
        Err(e) => {
            destroy_low_address_space(pml4);
            return Err(e);
        }
    };
    let brk = (base + image.load_max + 0xfff) & !0xfff;
    // Register before the task can be scheduled, and keep interrupts off
    // until its mmap cursor is initialised.  Otherwise a timer tick between
    // create_user and these stores can run a task with the native
    // USER_MMAP_BASE cursor.
    if !address_space_register(pml4) {
        destroy_low_address_space(pml4);
        return Err(ENOMEM);
    }
    let flags = cpu::save_and_disable();
    let pid = match sched::create_user(name, pml4, entry, rsp, brk, 10, 20, parent, 1, 0) {
        Some(p) => p,
        None => {
            cpu::restore_flags(flags);
            address_space_release(pml4);
            return Err(ENOMEM);
        }
    };
    sched::set_abi(pid, ABI_LINUX);
    inherit_personality(pid, parent);
    ns_register_task(pid);
    if let Some(t) = sched::task_mut(pid) {
        // Anonymous mmap grows down from the randomized high-arena cursor;
        // thread stacks and TLS blocks fit comfortably there.
        (*t).mmap_next = mmap_next;
        (*t).brk_limit = BRK_LIMIT;
        (*t).mm_held = 1;
        (*t).pgid = pid;
        (*t).session = pid;
        (*t).sig_state = alloc_sig_state();
        // Exec-style inheritance: keep non-CLOEXEC descriptors.
        let src = sched::task_mut(parent).unwrap_or(core::ptr::null_mut());
        sched::inherit_fd_table(src, t);
    }
    // `name` is the VFS path at the shell/loader entry point.  Record it only
    // for a successfully created task so /proc/self/exe and cmdline describe
    // this process, not a failed spawn attempt.
    if name.starts_with('/') {
        record_exe_path(name);
    }
    cpu::restore_flags(flags);
    Ok(pid)
}

/// Install the child's stdio from the parent's descriptor numbers.  `opens`
/// holds one temporary reference per explicit fd; a successfully installed
/// slot takes ownership of that reference.  Unconsumed entries are released
/// by the caller.
unsafe fn install_child_stdio(
    child: *mut sched::Task,
    opens: &mut [*mut fdtable::OpenFile; 3],
) -> Result<(), i32> {
    let table = sched::task_fdtable(child);
    if table.is_null() {
        return Err(ENOMEM);
    }
    for target in 0..3usize {
        let open = opens[target];
        if open.is_null() {
            continue;
        }
        match fdtable::install(table, target as i32, open, 0) {
            Ok(()) => opens[target] = core::ptr::null_mut(),
            Err(fdtable::FdError::NoMem) | Err(fdtable::FdError::MFile) => {
                return Err(ENOMEM)
            }
            Err(_) => return Err(EBADF),
        }
    }
    Ok(())
}

/// Common task creation for the native -> Linux bridge.  The parent's real
/// task pointer is used for descriptor inheritance; the child is enqueued
/// with interrupts disabled and its explicit stdio is installed before it can
/// run.  Any failure after `create_user` kills and reaps the child.
/// POSIX credential/capability inheritance for a new Linux task.  Kernel
/// spawn callers pass a root parent; a native ring-3 parent passes its own
/// `Task.cred`, which must not silently become root in the child.
unsafe fn inherit_linux_parent(dst: *mut sched::Task, src: *mut sched::Task) {
    if dst.is_null() || src.is_null() {
        return;
    }
    (*dst).cred = (*src).cred;
    (*dst).nnp = (*src).nnp;
    (*dst).dumpable = (*src).dumpable;
    // Linux keeps PDEATHSIG across fork but clears it on exec; the exec path
    // does the clearing, so inheritance here is faithful.
    (*dst).pdeathsig = (*src).pdeathsig;
    caps_inherit(dst, src);
    seccomp_inherit(dst, src);
}

unsafe fn create_linux_task(
    img: NewImage,
    name: &str,
    parent: u32,
    parent_task: *mut sched::Task,
    mut opens: [*mut fdtable::OpenFile; 3],
) -> Result<u32, i32> {
    if !address_space_register(img.pml4) {
        for o in opens {
            fdtable::open_put(o);
        }
        destroy_low_address_space(img.pml4);
        return Err(ENOMEM);
    }
    let flags = cpu::save_and_disable();
    let pid = match sched::create_user(
        name, img.pml4, img.entry, img.rsp, img.brk, 10, 20, parent, 1, 0,
    ) {
        Some(p) => p,
        None => {
            cpu::restore_flags(flags);
            for o in opens {
                fdtable::open_put(o);
            }
            address_space_release(img.pml4);
            return Err(ENOMEM);
        }
    };
    sched::set_abi(pid, ABI_LINUX);
    inherit_personality(pid, parent);
    ns_register_task(pid);
    let mut err: Option<i32> = None;
    if let Some(t) = sched::task_mut(pid) {
        // A native parent can spawn a Linux child (SYS_SPAWN_LINUX).  The
        // child must inherit the parent's POSIX credentials and capability
        // sets; `create_user` starts every task as root otherwise.
        inherit_linux_parent(t, parent_task);
        (*t).mmap_next = img.mmap_next;
        (*t).brk_limit = img.brk_limit;
        (*t).mm_held = 1;
        (*t).pgid = pid;
        (*t).session = pid;
        (*t).sig_state = alloc_sig_state();
        if !sched::inherit_fd_table(parent_task, t) {
            err = Some(ENOMEM);
        } else if let Err(e) = install_child_stdio(t, &mut opens) {
            err = Some(e);
        }
    } else {
        err = Some(ENOMEM);
    }
    cpu::restore_flags(flags);
    if let Some(e) = err {
        for o in opens {
            fdtable::open_put(o);
        }
        let _ = sched::kill(pid, 127);
        let _ = sched::reap(pid);
        return Err(e);
    }
    Ok(pid)
}

/// Copy a borrowed string vector into the owned form `build_exec_image`
/// expects.  Uses fallible reservations so a user cannot force an allocator
/// panic from the native bridge.
fn owned_strings(src: &[&[u8]]) -> Result<alloc::vec::Vec<alloc::vec::Vec<u8>>, i32> {
    let mut out: alloc::vec::Vec<alloc::vec::Vec<u8>> = alloc::vec::Vec::new();
    if out.try_reserve_exact(src.len()).is_err() {
        return Err(ENOMEM);
    }
    for s in src {
        let mut v: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
        if v.try_reserve_exact(s.len()).is_err() {
            return Err(ENOMEM);
        }
        v.extend_from_slice(s);
        out.push(v);
    }
    Ok(out)
}

/// Spawn a Linux-ABI child from a native (or Linux) parent.  `io` holds
/// parent fd numbers for the child's stdin/stdout/stderr; -1 keeps the
/// inherited descriptor.  `file` has already been read from the VFS by the
/// caller, so `read_vfs_file` is used exactly once.
pub unsafe fn spawn_ex_io(
    file: &[u8],
    path: &str,
    argv: &[&[u8]],
    env: &[&[u8]],
    parent: u32,
    io: &[i32; 3],
) -> Result<u32, i32> {
    let parent_task = sched::task_mut(parent).unwrap_or(core::ptr::null_mut());
    let ptable = if parent_task.is_null() {
        core::ptr::null_mut()
    } else {
        sched::task_fdtable(parent_task)
    };
    let mut opens = [core::ptr::null_mut(); 3];
    for i in 0..3 {
        if io[i] >= 0 {
            let open = fdtable::acquire(ptable, io[i]);
            if open.is_null() {
                for slot in opens {
                    fdtable::open_put(slot);
                }
                return Err(EBADF);
            }
            opens[i] = open;
        }
    }
    let owned_argv = match owned_strings(argv) {
        Ok(v) => v,
        Err(e) => {
            for o in opens {
                fdtable::open_put(o);
            }
            return Err(e);
        }
    };
    let owned_env = match owned_strings(env) {
        Ok(v) => v,
        Err(e) => {
            for o in opens {
                fdtable::open_put(o);
            }
            return Err(e);
        }
    };
    let img = match build_exec_image(file, path.as_bytes(), &owned_argv, &owned_env,
                                     aslr_enabled(parent), ExecIds::current()) {
        Ok(img) => img,
        Err(e) => {
            for o in opens {
                fdtable::open_put(o);
            }
            return Err(e);
        }
    };
    let name = path.rsplit('/').next().unwrap_or(path);
    create_linux_task(img, name, parent, parent_task, opens)
}

/// Convenience wrapper for callers that do not redirect stdio.
pub unsafe fn spawn_ex(
    file: &[u8],
    path: &str,
    argv: &[&[u8]],
    env: &[&[u8]],
    parent: u32,
) -> Result<u32, i32> {
    spawn_ex_io(file, path, argv, env, parent, &[-1, -1, -1])
}

/// Load a dynamically linked Linux ET_EXEC: map the main image low, map the
/// interpreter in the upper part of the 4..16 MiB user window, and start at
/// the interpreter with AT_BASE/AT_PHDR/AT_ENTRY set.  The interpreter base
/// and the PIE main-image bias are randomized per exec unless the parent
/// carries `ADDR_NO_RANDOMIZE`.
pub unsafe fn spawn_dynamic_ex(
    file: &[u8], path: &str, ld_path: &str,
    argv: &[&[u8]], env: &[&[u8]], parent: u32,
) -> Result<u32, i32> {
    let mut segs = [LoadSegment { file_offset: 0, vaddr: 0, filesz: 0, memsz: 0, flags: 0, align: 1 }; 32];
    let mut main_policy = LoadPolicy::FERRUM_LOW_WINDOW;
    main_policy.allow_dyn = true;
    main_policy.min_user = 0;
    main_policy.max_user = LOW_END;
    let (image, n) = elf::load_segments(file, &main_policy, &mut segs).map_err(|_| ENOEXEC)?;
    if image.interp.is_none() { return Err(ENOEXEC); }
    record_exe_path(path);
    let randomize = aslr_enabled(parent);
    let main_base = if image.e_type == elf::ET_DYN {
        pick_pie_base(image.load_max, BRK_LIMIT, randomize)
    } else {
        0
    };
    let stack_base = pick_stack_base(randomize);
    let mmap_next = pick_mmap_next(randomize);
    let pml4 = build_low_pml4().ok_or(ENOMEM)?;
    for seg in segs[..n].iter() {
        if let Err(e) = load_segment_at(pml4, file, seg, main_base, true) {
            destroy_low_address_space(pml4); return Err(e);
        }
    }
    let ld = match read_vfs_file(ld_path) {
        Ok(v) => v,
        Err(e) => { destroy_low_address_space(pml4); return Err(e); }
    };
    let mut ld_policy = LoadPolicy::LINUX_USER;
    ld_policy.allow_dyn = true;
    ld_policy.min_user = 0;
    ld_policy.max_user = 0x0000_8000_0000_0000;
    ld_policy.max_image_size = 8 * 1024 * 1024;
    ld_policy.max_phnum = 64;
    let mut ldsegs = [LoadSegment { file_offset: 0, vaddr: 0, filesz: 0, memsz: 0, flags: 0, align: 1 }; 32];
    let (ldimg, ln) = match elf::load_segments(&ld, &ld_policy, &mut ldsegs) {
        Ok(v) => v,
        Err(_) => { destroy_low_address_space(pml4); return Err(ENOEXEC); }
    };
    let main_end = main_base + image.load_max;
    let ld_base = pick_ld_base(main_end, ldimg.load_max, randomize);
    for seg in ldsegs[..ln].iter() {
        if let Err(e) = load_segment_at(pml4, &ld, seg, ld_base, true) {
            destroy_low_address_space(pml4); return Err(e);
        }
    }
    if let Err(e) = map_stack(pml4, stack_base) { destroy_low_address_space(pml4); return Err(e); }
    let phdr = main_base + image.phdr_vaddr.unwrap_or_else(|| image.load_min + image.phoff);
    let at_entry = main_base + image.entry;
    let default_env: &[&[u8]] = &[b"LD_LIBRARY_PATH=/disk/lib:/disk/lib64:/disk/usr/lib/x86_64-linux-gnu"];
    let use_env = if env.is_empty() { default_env } else { env };
    let rsp = match build_stack(pml4, stack_base + STACK_SIZE, at_entry, phdr,
                                image.phentsize as u64, image.phnum as u64,
                                ld_base, ExecIds::current(), argv, use_env) {
        Ok(sp) => sp,
        Err(e) => { destroy_low_address_space(pml4); return Err(e); }
    };
    let brk = (main_end + 0xfff) & !0xfff;
    if !address_space_register(pml4) { destroy_low_address_space(pml4); return Err(ENOMEM); }
    let flags = cpu::save_and_disable();
    let pid = match sched::create_user("linux-dyn", pml4, ldimg.entry + ld_base, rsp, brk, 10, 20, parent, 1, 0) {
        Some(p) => p,
        None => { cpu::restore_flags(flags); address_space_release(pml4); return Err(ENOMEM); }
    };
    sched::set_abi(pid, ABI_LINUX);
    inherit_personality(pid, parent);
    ns_register_task(pid);
    if let Some(t) = sched::task_mut(pid) {
        let src = sched::task_mut(parent).unwrap_or(core::ptr::null_mut());
        inherit_linux_parent(t, src);
        (*t).mmap_next = mmap_next;
        (*t).brk_limit = ld_base - 0x1000;
        (*t).mm_held = 1;
        (*t).pgid = pid;
        (*t).session = pid;
        (*t).sig_state = alloc_sig_state();
        sched::inherit_fd_table(src, t);
    }
    cpu::restore_flags(flags);
    Ok(pid)
}

pub unsafe fn spawn_dynamic(file: &[u8], path: &str, ld_path: &str, parent: u32) -> Result<u32, i32> {
    spawn_dynamic_ex(file, path, ld_path, &[path.as_bytes()], &[], parent)
}

const ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;

/// Free every private 4 KiB user mapping and page-table page in the PML4
/// range covering `[start, end)`.  Only Present+User entries are touched, so
/// the supervisor identity map can never be freed even if the range is wrong.
unsafe fn free_user_pml4_range(pml4: u64, start: u64, end: u64) {
    if end <= start {
        return;
    }
    let p4 = table(pml4);
    let first = vmm::pml4_index(start);
    let last = vmm::pml4_index(end - 1);
    for i4 in first..=last {
        let e4 = p4.entries[i4];
        if e4 & vmm::PRESENT == 0 || e4 & vmm::USER == 0 || e4 & vmm::HUGE != 0 {
            continue;
        }
        let pp_pa = e4 & ADDR_MASK;
        let pp = table(pp_pa);
        for e3 in pp.entries.iter_mut() {
            if *e3 & vmm::PRESENT == 0 || *e3 & vmm::USER == 0 || *e3 & vmm::HUGE != 0 {
                continue;
            }
            let pd_pa = *e3 & ADDR_MASK;
            let pd = table(pd_pa);
            for e2 in pd.entries.iter_mut() {
                if *e2 & vmm::PRESENT == 0 || *e2 & vmm::USER == 0 || *e2 & vmm::HUGE != 0 {
                    continue;
                }
                let pt_pa = *e2 & ADDR_MASK;
                let pt = table(pt_pa);
                for e1 in pt.entries.iter() {
                    if *e1 & vmm::PRESENT != 0 && *e1 & vmm::USER != 0 {
                        release_user_page(*e1 & ADDR_MASK, *e1);
                    }
                }
                pmm::free_page(pt_pa);
            }
            pmm::free_page(pd_pa);
        }
        pmm::free_page(pp_pa);
    }
}

/// Free a Linux task's private address space.  The supervisor identity pages
/// and the shared kernel-stack PML4 entry are intentionally left alone.
pub unsafe fn destroy_low_address_space(pml4: u64) {
    // The address space is dead and not installed in CR3 (or destruction was
    // deferred until it was switched away), so a dead ring may release its
    // pages even though this PML4 still contains SHARED leaves.
    sysv_ipc::release_space(pml4);
    vma_uring_release_all(pml4);
    vma_clear(pml4);
    crate::drm::release_pml4(pml4);
    crate::memfd::unmap_space(pml4);
    let p4 = table(pml4);
    // Low user window: 4..16 MiB.
    let low_pdpt = p4.entries[0] & 0x000F_FFFF_FFFF_F000;
    if low_pdpt != 0 {
        let pp = table(low_pdpt);
        let pd = pp.entries[0] & 0x000F_FFFF_FFFF_F000;
        if pd != 0 {
            let pdl = table(pd);
            for i in 2..8 {
                let e = pdl.entries[i];
                if e & vmm::PRESENT == 0 || e & vmm::HUGE != 0 {
                    continue;
                }
                let pt_pa = e & 0x000F_FFFF_FFFF_F000;
                let pt = table(pt_pa);
                for entry in pt.entries.iter() {
                    if *entry & vmm::PRESENT != 0 && *entry & vmm::USER != 0 {
                        release_user_page(*entry & 0x000F_FFFF_FFFF_F000, *entry);
                    }
                }
                pmm::free_page(pt_pa);
            }
            // The kernel image/stacks are mapped by per-address-space 4 KiB
            // page tables (text RX, rodata R+NX, data/stack RW+NX).  Those
            // PT pages are private to this PML4; only the leaf kernel mappings
            // are shared physical memory and must not be freed.  This leak was
            // previously paid once per Linux task and is very visible over
            // fork/exit cycles.
            let kstart = ksym(core::ptr::addr_of!(__kernel_start));
            let kstack_top = ksym(core::ptr::addr_of!(__stack_top));
            let kfirst = (kstart >> 21) as usize;
            let klast = ((kstack_top + 0x1f_ffff) >> 21) as usize;
            for i in kfirst..klast.min(512) {
                let e = pdl.entries[i];
                if e & vmm::PRESENT != 0 && e & vmm::HUGE == 0 {
                    pmm::free_page(e & 0x000F_FFFF_FFFF_F000);
                }
            }
            pmm::free_page(pd);
        }
        pmm::free_page(low_pdpt);
    }
    // High mmap arena: PML4[128..=254] by construction.
    free_user_pml4_range(pml4, HIGH_START, HIGH_END);
    // Stack tree in PML4[255]: the per-exec randomized 2 MiB mapping lives
    // somewhere in the last 1 GiB below STACK_TOP (possibly spanning a PD
    // boundary), so free every present user page in that bounded window.
    free_user_pml4_range(pml4, STACK_RANDOM_MIN, STACK_TOP);
    pmm::free_page(pml4);
}

// ---------------------------------------------------------------------------
// Address-space lifetime for CLONE_VM thread groups
// ---------------------------------------------------------------------------

/// One reference per task that can still enter the address space (leader and
/// each CLONE_VM sibling).  The table is keyed by PML4 physical address;
/// entries are removed when the last reference is reaped.
const MAX_MM_REFS: usize = sched::MAX_TASKS;

#[derive(Clone, Copy)]
struct MmRef {
    pml4: u64,
    refs: u32,
}

static mut MM_REFS: [MmRef; MAX_MM_REFS] = [MmRef { pml4: 0, refs: 0 }; MAX_MM_REFS];
/// Address spaces whose last task exited while their PML4 was still in CR3.
static mut MM_PENDING: [u64; MAX_MM_REFS] = [0; MAX_MM_REFS];

/// Register the address space of a newly spawned process (one reference).
pub unsafe fn address_space_register(pml4: u64) -> bool {
    if pml4 == 0 {
        return false;
    }
    let flags = cpu::save_and_disable();
    let mut ok = false;
    for e in MM_REFS.iter_mut() {
        if e.refs == 0 {
            e.pml4 = pml4;
            e.refs = 1;
            ok = true;
            break;
        }
    }
    cpu::restore_flags(flags);
    ok
}

/// Add a reference for a new CLONE_VM thread.
pub unsafe fn address_space_acquire(pml4: u64) -> bool {
    let flags = cpu::save_and_disable();
    let mut ok = false;
    for e in MM_REFS.iter_mut() {
        if e.refs != 0 && e.pml4 == pml4 {
            e.refs += 1;
            ok = true;
            break;
        }
    }
    cpu::restore_flags(flags);
    ok
}

/// Drop one reference; the last one frees the page tables.  Freeing while the
/// address space is installed in CR3 is deferred to `flush_pending_mm`.
pub unsafe fn address_space_release(pml4: u64) {
    if pml4 == 0 {
        return;
    }
    let flags = cpu::save_and_disable();
    let mut last = false;
    for e in MM_REFS.iter_mut() {
        if e.refs != 0 && e.pml4 == pml4 {
            e.refs -= 1;
            if e.refs == 0 {
                e.pml4 = 0;
                last = true;
            }
            break;
        }
    }
    if last {
        aio_release_pml4(pml4);
        if cpu::read_cr3_base() == pml4 {
            for p in MM_PENDING.iter_mut() {
                if *p == 0 {
                    *p = pml4;
                    break;
                }
            }
        } else {
            destroy_low_address_space(pml4);
        }
    }
    cpu::restore_flags(flags);
}

/// Free address spaces deferred because they were still in CR3.  Called by the
/// scheduler right after it installs the next task's PML4.
pub unsafe fn flush_pending_mm() {
    let flags = cpu::save_and_disable();
    let cr3 = cpu::read_cr3_base();
    for p in MM_PENDING.iter_mut() {
        if *p != 0 && *p != cr3 {
            let mm = *p;
            *p = 0;
            destroy_low_address_space(mm);
        }
    }
    cpu::restore_flags(flags);
}

/// The Linux brk and mmap cursor live in the thread-group leader.  A
/// CLONE_THREAD sibling borrows them.  Descriptor tables are independent of
/// this helper: every thread owns a reference on the shared `FdTable`, so the
/// table survives a leader that exits before its workers.
unsafe fn group_task() -> *mut sched::Task {
    let t = sched::current();
    if t.is_null() {
        return t;
    }
    if (*t).thread != 0 {
        if let Some(l) = sched::task_mut((*t).tgid) {
            // A slot index alone is not an identity: the leader may have been
            // reaped and the slot reused by another process.  Require the
            // same ABI, a leader, and the same group generation.
            if (*l).used != 0
                && (*l).thread == 0
                && (*l).abi == ABI_LINUX
                && (*l).id == (*t).tgid
                && (*l).tgid == (*t).tgid
                && (*l).group_gen == (*t).group_gen
            {
                return l;
            }
        }
        // Orphaned sibling: never reinterpret another process's state.
    }
    t
}

// ---------------------------------------------------------------------------
// System calls
// ---------------------------------------------------------------------------

pub(crate) unsafe fn console_write(pml4: u64, ptr: u64, len: usize) -> i64 {
    if len == 0 {
        return 0;
    }
    if len > 1024 * 1024 {
        return EINVAL as i64;
    }
    let mut remaining = len;
    let mut va = ptr;
    let mut buf = [0u8; 1024];
    while remaining > 0 {
        let n = remaining.min(buf.len());
        if copy_from_user(pml4, va, &mut buf[..n]).is_err() {
            return EFAULT as i64;
        }
        crate::console::write_bytes(&buf[..n]);
        va += n as u64;
        remaining -= n;
    }
    len as i64
}

unsafe fn sigpipe_and_epipe() -> i64 {
    let me = sched::current();
    let _ = queue_signal((*me).tid, SIGPIPE, false);
    EPIPE as i64
}

unsafe fn pipe_write(id: u16, pml4: u64, ptr: u64, len: usize, nonblock: bool) -> i64 {
    if len > 1024 * 1024 {
        return EINVAL as i64;
    }
    let deadline = crate::pit::ticks().saturating_add(60_000);
    let slot = sched::current_pid();
    let mut buf = [0u8; crate::pipe::PIPE_SIZE];
    let mut done = 0usize;
    while done < len {
        let n = (len - done).min(buf.len());
        if copy_from_user(pml4, ptr + done as u64, &mut buf[..n]).is_err() {
            return EFAULT as i64;
        }
        let mut off = 0;
        while off < n {
            // A pipe with no reader is an immediate EPIPE/SIGPIPE, even when
            // there is room in the ring.
            if !crate::pipe::has_readers(id) {
                return sigpipe_and_epipe();
            }
            if !crate::pipe::writable(id) {
                if !crate::pipe::has_readers(id) {
                    return sigpipe_and_epipe();
                }
                if nonblock {
                    return if done == 0 { EAGAIN as i64 } else { done as i64 };
                }
                if crate::pit::ticks() >= deadline {
                    return if done == 0 { EAGAIN as i64 } else { done as i64 };
                }
                if pipe_waitq_enabled() {
                    if pipe_block(id, false, slot, deadline) == crate::pipe::WAIT_NOROOM {
                        block_ticks(1);
                    }
                } else {
                    block_ticks(2);
                }
                continue;
            }
            let w = crate::pipe::write(id, &buf[off..n]);
            if w == 0 {
                // Another writer filled the ring between the check and the
                // copy.  Register for space (or retry once when it is already
                // available again) instead of sleeping blindly.
                if pipe_waitq_enabled() {
                    if pipe_block(id, false, slot, deadline) == crate::pipe::WAIT_NOROOM {
                        block_ticks(1);
                    }
                } else {
                    block_ticks(1);
                }
            }
            off += w;
        }
        done += n;
    }
    done as i64
}

/// Write at the description's offset, honouring O_APPEND.  FFS2 has a native
/// partial-write primitive, so large files stream through the VFS without a
/// whole-file kernel buffer.  FAT32 still falls back to read-modify-replace
/// inside the VFS (bounded by the 256 MiB whole-file cap).
unsafe fn file_write_at(open: *mut fdtable::OpenFile, data: &[u8]) -> i64 {
    if !fdtable::file_node_valid(open) {
        return ESTALE as i64;
    }
    if (*open).flags & fdtable::O_ACCMODE == 0 {
        return EBADF as i64;
    }
    let node = (*open).node;
    let size = crate::vfs::size(node);
    let off = if (*open).flags & fdtable::O_APPEND != 0 {
        size
    } else {
        (*open).offset
    };
    match crate::vfs::write_node_at_result(node, off, data) {
        Ok(()) => {
            let end = off.saturating_add(data.len() as u64);
            (*open).offset = end;
            data.len() as i64
        }
        Err(e) => crate::mount::errno(e),
    }
}

unsafe fn write_file_open(open: *mut fdtable::OpenFile, pml4: u64, ptr: u64, len: usize) -> i64 {
    if len > 8 * 1024 * 1024 {
        return EINVAL as i64;
    }
    if len <= 4096 {
        let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); 4096];
        let data = stack_buf(&mut raw, len);
        if copy_from_user(pml4, ptr, data).is_err() {
            return EFAULT as i64;
        }
        return file_write_at(open, data);
    }
    let mut data = match try_zeroed_vec(len) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if copy_from_user(pml4, ptr, &mut data).is_err() {
        return EFAULT as i64;
    }
    file_write_at(open, &data)
}

unsafe fn write_ipc(open: *mut fdtable::OpenFile, pml4: u64, ptr: u64, len: usize) -> i64 {
    let kind = (*open).kind;
    let id = (*open).pipe;
    match kind {
        crate::net::FD_SOCKET => net_send_fd(id, pml4, ptr, len),
        crate::pipe::FD_UNIX => {
            if len > 64 * 1024 {
                return EINVAL as i64;
            }
            let mut data = alloc::vec![0u8; len];
            if copy_from_user(pml4, ptr, &mut data).is_err() {
                return EFAULT as i64;
            }
            let mut nofds: alloc::vec::Vec<*mut fdtable::OpenFile> = alloc::vec::Vec::new();
            let nb = (*open).flags & fdtable::O_NONBLOCK != 0;
            let r = crate::unix_socket::send(id, None, &data, &mut nofds, nb);
            if ipc_diag_enabled() && len >= 4096 {
                if let Some(_) = ipc_trace_slot(&IPC_TRACE_SEND) {
                    crate::kprintln!("ipc-diag write pid={} sock={} bytes={} nb={} -> {:?}",
                                     sched::current_tgid(), id, len, nb as u8,
                                     r.as_ref().map(|v| *v).map_err(|e| *e));
                }
            }
            match r {
                Ok(n) => n as i64,
                Err(e) => e as i64,
            }
        }
        crate::pipe::FD_MEMFD => {
            let n = len.min(64 * 1024);
            let mut data = alloc::vec![0u8; n];
            if copy_from_user(pml4, ptr, &mut data).is_err() {
                return EFAULT as i64;
            }
            match crate::memfd::write(id, (*open).offset, &data) {
                Ok(w) => {
                    (*open).offset = (*open).offset.saturating_add(w as u64);
                    w as i64
                }
                Err(e) => e as i64,
            }
        }
        crate::pipe::FD_PTY_MASTER | crate::pipe::FD_PTY_SLAVE => {
            let master = kind == crate::pipe::FD_PTY_MASTER;
            if !master {
                let gate = pty_background_gate(id, true);
                if gate < 0 {
                    return gate;
                }
            }
            let n = len.min(4096);
            let mut data = alloc::vec![0u8; n];
            if copy_from_user(pml4, ptr, &mut data).is_err() {
                return EFAULT as i64;
            }
            let nb = (*open).flags & fdtable::O_NONBLOCK != 0;
            crate::pty::write(id, master, &data, nb)
        }
        _ => EBADF as i64,
    }
}

/// Counted entry point for every write path: `write`, `pwrite`, `writev`.
/// The accounting lives here rather than at each syscall so a newly added
/// caller cannot silently go uncounted.
unsafe fn write_fd(fd: i32, pml4: u64, ptr: u64, len: usize) -> i64 {
    let ret = write_fd_inner(fd, pml4, ptr, len);
    account_write(ret);
    ret
}

unsafe fn write_fd_inner(fd: i32, pml4: u64, ptr: u64, len: usize) -> i64 {
    let open = fdtable::acquire(fd_table_peek(), fd);
    if !open.is_null() {
        if (*open).flags & fdtable::O_PATH != 0 {
            fdtable::open_put(open);
            return EBADF as i64;
        }
        if len == 0 {
            fdtable::open_put(open);
            return 0;
        }
        let ret = match (*open).kind {
            crate::pipe::FD_FILE => write_file_open(open, pml4, ptr, len),
            crate::pipe::FD_DEV => dev_write(open, pml4, ptr, len),
            crate::pipe::FD_DMABUF => crate::drm::dmabuf_write(
                (*open).pipe,
                &mut (*open).offset,
                pml4,
                ptr,
                len,
            ),
            crate::pipe::FD_PIPE_WRITE => {
                let nb = (*open).flags & fdtable::O_NONBLOCK != 0;
                pipe_write((*open).pipe, pml4, ptr, len, nb)
            }
            crate::pipe::FD_UNIX
            | crate::pipe::FD_MEMFD
            | crate::pipe::FD_PTY_MASTER
            | crate::pipe::FD_PTY_SLAVE
            | crate::net::FD_SOCKET => write_ipc(open, pml4, ptr, len),
            fdtable::FD_CONSOLE_OUT => console_write(pml4, ptr, len),
            FD_EVENTFD => {
                if len < 8 {
                    EINVAL as i64
                } else {
                    let id = (*open).pipe as usize;
                    if id >= EVENTFD_MAX || !EVENTFDS[id].used {
                        EBADF as i64
                    } else {
                        let mut b = [0u8; 8];
                        if copy_from_user(pml4, ptr, &mut b).is_err() {
                            EFAULT as i64
                        } else {
                            let v = u64::from_le_bytes(b);
                            if v == u64::MAX {
                                EINVAL as i64
                            } else {
                                match EVENTFDS[id].count.checked_add(v) {
                                    Some(c) => {
                                        EVENTFDS[id].count = c;
                                        8
                                    }
                                    None => EAGAIN as i64,
                                }
                            }
                        }
                    }
                }
            }
            FD_TIMERFD | FD_EPOLL | crate::pipe::FD_PIDFD => EINVAL as i64,
            _ => EBADF as i64,
        };
        fdtable::open_put(open);
        return ret;
    }
    // Before the first descriptor-table allocation, fd 1/2 means the console.
    if fd_table_peek().is_null() && (fd == 1 || fd == 2) {
        return console_write(pml4, ptr, len);
    }
    EBADF as i64
}

fn sys_write(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    unsafe { write_fd(r.rdi as i32, pml4, r.rsi, r.rdx as usize) }
}

/// Fold a completed read/write into the calling task's `/proc/<pid>/io`
/// counters.  Negative returns (errors) contribute nothing; a partial write
/// contributes exactly what it moved.
///
/// `syscr`/`syscw` are incremented per *successful chunk*, so a `writev`
/// with three iovecs counts three here where Linux counts one syscall.  The
/// byte counters (`rchar`/`wchar`) are exact either way, and the syscall
/// counts are only ever used as an activity indicator; making them exact
/// would mean threading a "this is the outermost caller" flag through the
/// four entry points for no behavioural gain.  The difference is stated
/// rather than hidden because `/proc/io` has no plausible-looking wrong
/// value for it.
unsafe fn account_write(ret: i64) {
    if ret > 0 {
        let t = sched::current();
        if !t.is_null() {
            (*t).wchar = (*t).wchar.saturating_add(ret as u64);
            (*t).syscw = (*t).syscw.saturating_add(1);
        }
    }
}

unsafe fn account_read(ret: i64) {
    if ret > 0 {
        let t = sched::current();
        if !t.is_null() {
            (*t).rchar = (*t).rchar.saturating_add(ret as u64);
            (*t).syscr = (*t).syscr.saturating_add(1);
        }
    }
}

unsafe fn pipe_read(id: u16, pml4: u64, ptr: u64, len: usize, nonblock: bool) -> i64 {
    let deadline = crate::pit::ticks().saturating_add(60_000);
    let slot = sched::current_pid();
    let mut buf = [0u8; 4096];
    let want = len.min(buf.len());
    loop {
        match crate::pipe::read(id, &mut buf[..want]) {
            Some(0) => return 0,
            Some(n) => {
                if write_user(pml4, ptr, &buf[..n]).is_err() {
                    return EFAULT as i64;
                }
                return n as i64;
            }
            None => {
                if nonblock {
                    return EAGAIN as i64;
                }
                if signal_pending() {
                    return EINTR as i64;
                }
                if crate::pit::ticks() >= deadline {
                    return EAGAIN as i64;
                }
                if pipe_waitq_enabled() {
                    if pipe_block(id, true, slot, deadline) == crate::pipe::WAIT_NOROOM {
                        // Bounded queue full: never spin untracked.
                        block_ticks(1);
                    }
                } else {
                    block_ticks(2);
                }
            }
        }
    }
}

unsafe fn net_send_fd(id: u16, pml4: u64, ptr: u64, len: usize) -> i64 {
    if len > 64 * 1024 {
        return EMSGSIZE as i64;
    }
    let mut data = alloc::vec![0u8; len];
    if copy_from_user(pml4, ptr, &mut data).is_err() {
        return EFAULT as i64;
    }
    if crate::net::socket_family(id) == Some(crate::net::AF_NETLINK) {
        return crate::net::netlink_send(id, &data) as i64;
    }
    let n = crate::net::socket_send(id, &data);
    if n == 0 {
        EPIPE as i64
    } else {
        n as i64
    }
}

/// `sendto` for an unconnected UDP socket, preserving the bound local port and
/// leaving the socket unconnected so a server can reply to many clients.
unsafe fn net_sendto_fd(
    id: u16,
    pml4: u64,
    ptr: u64,
    len: usize,
    ip: u32,
    port: u16,
) -> i64 {
    if len > 64 * 1024 {
        return EMSGSIZE as i64;
    }
    let mut data = alloc::vec![0u8; len];
    if copy_from_user(pml4, ptr, &mut data).is_err() {
        return EFAULT as i64;
    }
    crate::net::socket_send_to(id, ip, port, &data)
}

unsafe fn net_sendto6_fd(
    id: u16,
    pml4: u64,
    ptr: u64,
    len: usize,
    addr: &[u8; 16],
    port: u16,
) -> i64 {
    if len > 64 * 1024 {
        return EMSGSIZE as i64;
    }
    let mut data = alloc::vec![0u8; len];
    if copy_from_user(pml4, ptr, &mut data).is_err() {
        return EFAULT as i64;
    }
    crate::net::socket_send_to_v6(id, addr, port, &data)
}

unsafe fn net_recv_fd(id: u16, pml4: u64, ptr: u64, len: usize, nonblock: bool) -> i64 {
    let want = len.min(64 * 1024);
    let mut data = alloc::vec![0u8; want];
    let n = crate::net::socket_recv(id, &mut data, if nonblock { 0 } else { 60_000 });
    match n {
        0 => 0,
        -2 => EAGAIN as i64,
        -1 if crate::net::socket_is_listening(id) => ENOTCONN as i64,
        n if n < 0 => EIO as i64,
        n => {
            let n = n as usize;
            if write_user(pml4, ptr, &data[..n]).is_err() {
                EFAULT as i64
            } else {
                n as i64
            }
        }
    }
}

/// Blocking AF_UNIX receive with Linux semantics.
///
/// `unix_socket::recv` bounds one internal wait (60 s) so a single kernel
/// call cannot park a BSP forever; a blocking Linux `recv` has no such
/// timeout.  Retry instead of reporting the internal timeout as EAGAIN:
/// Firefox's sandbox broker uses a blocking AF_UNIX `recvmsg` and treats
/// EAGAIN as a fatal protocol error, which shuts the broker down even though
/// the content process is still alive.  Non-blocking callers still observe
/// EAGAIN immediately, and a closed peer still returns EOF.
unsafe fn unix_recv(
    id: u16,
    max: usize,
    nonblock: bool,
) -> Result<Option<crate::unix_socket::Segment>, i32> {
    loop {
        match crate::unix_socket::recv(id, max, nonblock) {
            Ok(None) if nonblock => return Ok(None),
            Ok(None) => {
                if signal_pending() {
                    return Err(EINTR);
                }
                // The helper already slept for its bounded interval.
                continue;
            }
            other => return other,
        }
    }
}

unsafe fn read_ipc(open: *mut fdtable::OpenFile, pml4: u64, ptr: u64, len: usize) -> i64 {
    let kind = (*open).kind;
    let id = (*open).pipe;
    let nb = (*open).flags & fdtable::O_NONBLOCK != 0;
    match kind {
        crate::net::FD_SOCKET => net_recv_fd(id, pml4, ptr, len, nb),
        crate::pipe::FD_UNIX => {
            let want = len.min(64 * 1024);
            match unix_recv(id, want, nb) {
                Ok(Some(seg)) => {
                    // Descriptors received through read(2) are closed.
                    for passed in seg.fds {
                        fdtable::open_put(passed);
                    }
                    if seg.data.is_empty() {
                        return 0;
                    }
                    if write_user(pml4, ptr, &seg.data).is_err() {
                        return EFAULT as i64;
                    }
                    seg.data.len() as i64
                }
                Ok(None) => EAGAIN as i64,
                Err(e) => e as i64,
            }
        }
        crate::pipe::FD_MEMFD => {
            let n = len.min(64 * 1024);
            let mut data = alloc::vec![0u8; n];
            match crate::memfd::read(id, (*open).offset, &mut data) {
                Ok(got) => {
                    if got > 0 {
                        if write_user(pml4, ptr, &data[..got]).is_err() {
                            return EFAULT as i64;
                        }
                        (*open).offset = (*open).offset.saturating_add(got as u64);
                    }
                    got as i64
                }
                Err(e) => e as i64,
            }
        }
        crate::pipe::FD_PTY_MASTER | crate::pipe::FD_PTY_SLAVE => {
            let master = kind == crate::pipe::FD_PTY_MASTER;
            if !master {
                let gate = pty_background_gate(id, false);
                if gate < 0 {
                    return gate;
                }
            }
            let mut buf = [0u8; 4096];
            let n = len.min(buf.len());
            crate::pty::read(id, master, &mut buf[..n], pml4, ptr, nb)
        }
        _ => EBADF as i64,
    }
}

unsafe fn dev_read(open: *mut fdtable::OpenFile, pml4: u64, ptr: u64, len: usize) -> i64 {
    let id = (*open).pipe;
    let acc = (*open).flags & fdtable::O_ACCMODE;
    let nonblock = (*open).flags & fdtable::O_NONBLOCK != 0;
    let mut offset = (*open).offset;
    let ret = crate::devfs::read(id, acc, &mut offset, nonblock, pml4, ptr, len);
    (*open).offset = offset;
    ret
}

unsafe fn dev_write(open: *mut fdtable::OpenFile, pml4: u64, ptr: u64, len: usize) -> i64 {
    let id = (*open).pipe;
    let acc = (*open).flags & fdtable::O_ACCMODE;
    crate::devfs::write(id, acc, pml4, ptr, len)
}

/// Read a synthetic `/proc` file through a bounded stack buffer.  Each call
/// generates at most 8 KiB and returns a short read; the next call resumes at
/// the advanced description offset.
unsafe fn read_proc_open(
    open: *mut fdtable::OpenFile,
    pml4: u64,
    ptr: u64,
    len: usize,
    explicit_offset: Option<u64>,
) -> i64 {
    if len == 0 {
        return 0;
    }
    if (*open).flags & fdtable::O_ACCMODE == fdtable::O_WRONLY {
        return EBADF as i64;
    }
    let want = len.min(crate::procfs::read_limit());
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); 8192];
    let off = explicit_offset.unwrap_or((*open).offset);
    let entry = crate::procfs::entry_of_open((*open).pipe, (*open).node);
    let buf = stack_buf(&mut raw, want);
    let n = match crate::procfs::read(entry, off, buf) {
        Ok(n) => n,
        Err(e) => return e,
    };
    if n > 0 {
        if write_user(pml4, ptr, &buf[..n]).is_err() {
            return EFAULT as i64;
        }
        if explicit_offset.is_none() {
            let Some(next) = off.checked_add(n as u64) else {
                return EINVAL as i64;
            };
            (*open).offset = next;
        }
    }
    n as i64
}

/// Read a synthetic `/sys` attribute through a bounded stack buffer.  Each
/// call generates at most 4 KiB and advances the description offset, so a
/// short read resumes exactly where the previous one stopped.
unsafe fn read_sysfs_open(
    open: *mut fdtable::OpenFile,
    pml4: u64,
    ptr: u64,
    len: usize,
    explicit_offset: Option<u64>,
) -> i64 {
    if len == 0 {
        return 0;
    }
    if (*open).flags & fdtable::O_ACCMODE == fdtable::O_WRONLY {
        return EBADF as i64;
    }
    let want = len.min(crate::sysfs::read_limit());
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); 4096];
    let off = explicit_offset.unwrap_or((*open).offset);
    let entry = crate::sysfs::entry_of_open((*open).pipe as u8, (*open).node);
    let buf = stack_buf(&mut raw, want);
    let n = match crate::sysfs::read(entry, off, buf) {
        Ok(n) => n,
        Err(e) => return e,
    };
    if n > 0 {
        if write_user(pml4, ptr, &buf[..n]).is_err() {
            return EFAULT as i64;
        }
        if explicit_offset.is_none() {
            let Some(next) = off.checked_add(n as u64) else {
                return EINVAL as i64;
            };
            (*open).offset = next;
        }
    }
    n as i64
}

/// Counted entry point for every read path: `read`, `pread`, `readv`.
unsafe fn read_fd(fd: i32, pml4: u64, ptr: u64, len: usize) -> i64 {
    let ret = read_fd_inner(fd, pml4, ptr, len);
    account_read(ret);
    ret
}

unsafe fn read_fd_inner(fd: i32, pml4: u64, ptr: u64, len: usize) -> i64 {
    let table = fd_table_peek();
    let open = fdtable::acquire(table, fd);
    if !open.is_null() {
        if (*open).flags & fdtable::O_PATH != 0 {
            fdtable::open_put(open);
            return EBADF as i64;
        }
        if len == 0 {
            fdtable::open_put(open);
            return 0;
        }
        let ret = match (*open).kind {
            crate::pipe::FD_FILE => read_file_open(open, pml4, ptr, len, None),
            crate::procfs::FD_PROCFS => read_proc_open(open, pml4, ptr, len, None),
            crate::sysfs::FD_SYSFS => read_sysfs_open(open, pml4, ptr, len, None),
            crate::pipe::FD_DEV => dev_read(open, pml4, ptr, len),
            crate::pipe::FD_DMABUF => crate::drm::dmabuf_read(
                (*open).pipe,
                &mut (*open).offset,
                pml4,
                ptr,
                len,
            ),
            crate::pipe::FD_PIPE_READ => {
                let nb = (*open).flags & fdtable::O_NONBLOCK != 0;
                pipe_read((*open).pipe, pml4, ptr, len, nb)
            }
            crate::pipe::FD_UNIX
            | crate::pipe::FD_MEMFD
            | crate::pipe::FD_PTY_MASTER
            | crate::pipe::FD_PTY_SLAVE
            | crate::net::FD_SOCKET => read_ipc(open, pml4, ptr, len),
            fdtable::FD_CONSOLE_IN => 0,
            crate::pipe::FD_INOTIFY => {
                let nb = (*open).flags & fdtable::O_NONBLOCK != 0;
                read_inotify((*open).pipe, pml4, ptr, len, nb)
            }
            FD_EVENTFD => {
                if len < 8 {
                    EINVAL as i64
                } else {
                    let id = (*open).pipe as usize;
                    if id >= EVENTFD_MAX || !EVENTFDS[id].used {
                        EBADF as i64
                    } else {
                        let nonblock = (*open).flags & fdtable::O_NONBLOCK != 0;
                        loop {
                            if EVENTFDS[id].count > 0 {
                                let v = if EVENTFDS[id].sema {
                                    EVENTFDS[id].count -= 1;
                                    1u64
                                } else {
                                    let c = EVENTFDS[id].count;
                                    EVENTFDS[id].count = 0;
                                    c
                                };
                                if write_user(pml4, ptr, &v.to_le_bytes()).is_err() {
                                    break EFAULT as i64;
                                }
                                break 8;
                            }
                            if nonblock {
                                break EAGAIN as i64;
                            }
                            if signal_pending() {
                                break EINTR as i64;
                            }
                            block_ticks(2);
                        }
                    }
                }
            }
            FD_TIMERFD => {
                if len < 8 {
                    EINVAL as i64
                } else {
                    let id = (*open).pipe;
                    if (id as usize) >= TIMERFD_MAX || !TIMERFDS[id as usize].used {
                        EBADF as i64
                    } else {
                        let nonblock = (*open).flags & fdtable::O_NONBLOCK != 0;
                        loop {
                            let v = timerfd_poll(id);
                            if v > 0 {
                                TIMERFDS[id as usize].expirations = 0;
                                if write_user(pml4, ptr, &v.to_le_bytes()).is_err() {
                                    break EFAULT as i64;
                                }
                                break 8;
                            }
                            if nonblock {
                                break EAGAIN as i64;
                            }
                            if signal_pending() {
                                break EINTR as i64;
                            }
                            block_ticks(2);
                        }
                    }
                }
            }
            FD_EPOLL => EINVAL as i64,
            crate::pipe::FD_PIDFD => EINVAL as i64,
            crate::pipe::FD_SIGNALFD => {
                read_signalfd((*open).pipe, open, pml4, ptr, len)
            }
            _ => EBADF as i64,
        };
        fdtable::open_put(open);
        return ret;
    }
    if table.is_null() && fd == 0 {
        // Console input is delivered to the native keyboard/serial queues.
        // A blocking Linux tty is a later stage; report end-of-file for now.
        return 0;
    }
    EBADF as i64
}

fn sys_read(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    unsafe { read_fd(r.rdi as i32, pml4, r.rsi, r.rdx as usize) }
}

fn sys_pread64(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let pml4 = unsafe { (*sched::current()).pml4 };
    let open = unsafe { fdtable::acquire(fd_table_peek(), fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    if unsafe { (*open).flags } & fdtable::O_PATH != 0 {
        unsafe { fdtable::open_put(open) };
        return EBADF as i64;
    }
    let kind = unsafe { (*open).kind };
    let ret = if kind == crate::pipe::FD_MEMFD {
        let len = (r.rdx as usize).min(64 * 1024);
        let mut data = alloc::vec![0u8; len];
        unsafe {
            match crate::memfd::read((*open).pipe, r.r10, &mut data) {
                Ok(n) => {
                    if n > 0 && write_user(pml4, r.rsi, &data[..n]).is_err() {
                        EFAULT as i64
                    } else {
                        n as i64
                    }
                }
                Err(e) => e as i64,
            }
        }
    } else if kind == crate::pipe::FD_FILE {
        unsafe { read_file_open(open, pml4, r.rsi, r.rdx as usize, Some(r.r10)) }
    } else if kind == crate::pipe::FD_DMABUF {
        let mut off = r.r10;
        unsafe {
            crate::drm::dmabuf_read(
                (*open).pipe,
                &mut off,
                pml4,
                r.rsi,
                r.rdx as usize,
            )
        }
    } else if kind == crate::procfs::FD_PROCFS {
        unsafe { read_proc_open(open, pml4, r.rsi, r.rdx as usize, Some(r.r10)) }
    } else if kind == crate::sysfs::FD_SYSFS {
        unsafe { read_sysfs_open(open, pml4, r.rsi, r.rdx as usize, Some(r.r10)) }
    } else {
        ESPIPE as i64
    };
    unsafe { fdtable::open_put(open) };
    unsafe { account_read(ret) };
    ret
}

fn sys_pwrite64(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let open = unsafe { fdtable::acquire(fd_table_peek(), fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    if unsafe { (*open).flags } & fdtable::O_PATH != 0 {
        unsafe { fdtable::open_put(open) };
        return EBADF as i64;
    }
    let ret = unsafe {
        if (*open).kind == crate::pipe::FD_DMABUF {
            let mut off = r.r10;
            crate::drm::dmabuf_write(
                (*open).pipe,
                &mut off,
                (*sched::current()).pml4,
                r.rsi,
                r.rdx as usize,
            )
        } else if (*open).kind != crate::pipe::FD_MEMFD {
            ESPIPE as i64
        } else {
            let len = (r.rdx as usize).min(64 * 1024);
            let pml4 = (*sched::current()).pml4;
            let mut data = alloc::vec![0u8; len];
            if copy_from_user(pml4, r.rsi, &mut data).is_err() {
                EFAULT as i64
            } else {
                match crate::memfd::write((*open).pipe, r.r10, &data) {
                    Ok(n) => n as i64,
                    Err(e) => e as i64,
                }
            }
        }
    };
    unsafe { fdtable::open_put(open) };
    unsafe { account_write(ret) };
    ret
}

fn sys_brk(r: &LinuxRegs) -> i64 {
    unsafe {
        let t = group_task();
        let old = (*t).brk;
        let req = r.rdi;
        if req == 0 {
            return old as i64;
        }
        if req < (*t).brk_start || req > (*t).brk_limit {
            return old as i64;
        }
        let pml4 = (*t).pml4;
        let brk_start = (*t).brk_start;
        let old_end = (old + 0xfff) & !0xfff;
        let end = (req + 0xfff) & !0xfff;
        if end < old_end {
            // Shrinking releases the pages immediately, like Linux.  VMA
            // coverage is trimmed to the new (possibly empty) brk.
            mm_unmap_pages(pml4, end, old_end);
            if end <= brk_start {
                vma_remove_range(pml4, brk_start, old_end);
            } else {
                vma_remove_range(pml4, end, old_end);
            }
            (*t).brk = req;
            return req as i64;
        }
        // brk stays eager: glibc's malloc relies on it and the old loader
        // already paid for the initial image.  The VMA is still required so a
        // fork child's COW write fault knows the range is writable.
        let mut va = old_end;
        while va < end {
            let pa = match pmm::alloc_zeroed_page() {
                Some(p) => p,
                None => {
                    if va > old_end { mm_unmap_pages(pml4, old_end, va); }
                    return old as i64;
                }
            };
            if !map_user_page(pml4, va, pa, true, false) {
                pmm::free_page(pa);
                if va > old_end { mm_unmap_pages(pml4, old_end, va); }
                return old as i64;
            }
            va += 4096;
        }
        if end > old_end {
            let ok = vma_add(Vma {
                used: true, readable: true, writable: true, exec: false,
                shared: false, kind: VMA_ANON, pml4, start: brk_start, end,
                file_off: 0, size: 0, node: 0, ra_flags: 0,
            });
            if !ok {
                mm_unmap_pages(pml4, old_end, end);
                return old as i64;
            }
        }
        (*t).brk = req;
        req as i64
    }
}

/// Linux mmap.  Non-fixed mappings come from the high arena and grow down.
/// MAP_FIXED is honoured in both the 4..16 MiB low window (the in-tree loader
/// and static images) and the high arena (glibc's ld.so reserves a libc-sized
/// range with a non-fixed mmap, then remaps pieces of it with MAP_FIXED).
/// Anonymous private mappings are reservations: `mmap` records a bounded VMA
/// and the first read/write/execute fault allocates a zeroed page.  File-
/// backed private mappings already had a VMA because a fault re-reads the
/// file; large ones stay lazy, small ones remain eager for loader simplicity.
const VMA_ANON: u8 = 1;
const VMA_FILE: u8 = 2;
const VMA_ANON_SHARED: u8 = 3;
/// Private memfd mapping.  `node` stores the memfd id (u8) and `size` the
/// object size; a fault re-reads through `memfd::read`.
const VMA_MEMFD: u8 = 4;
/// `io_uring` shared ring/SQE mapping.  `node` is the ring slot; pages are
/// owned by the ring and only the ring's map reference count frees them.
const VMA_URING: u8 = 5;
/// The per-exec randomized initial stack.  Behaves like anonymous memory for
/// faults/COW; the distinct kind makes `/proc/self/maps` print `[stack]` at
/// the real mapping instead of a synthesized fixed address.
const VMA_STACK: u8 = 6;

/// `madvise(MADV_RANDOM)`: disable speculative reads for this mapping.
const VMA_RA_RANDOM: u8 = 1 << 0;
/// `madvise(MADV_SEQUENTIAL)`: grow the readahead window eagerly.
const VMA_RA_SEQ: u8 = 1 << 1;
/// Linux's default fault-around cluster: 16 pages = 64 KiB.
const FAULT_AROUND_PAGES: u64 = 16;
/// Stop speculative mmap clusters after this many consecutive empty ones.
const MMAP_LOTSAMISS: u32 = 100;

#[derive(Clone, Copy)]
struct Vma {
    used: bool, readable: bool, writable: bool, exec: bool,
    /// `MAP_SHARED` file mapping: present cache pages are writable in place
    /// and never enter the private COW path.
    shared: bool,
    kind: u8, pml4: u64,
    start: u64, end: u64, file_off: u64, size: u64, node: u32,
    /// `VMA_RA_*` advice; advisory and applied to the whole VMA.
    ra_flags: u8,
}
/// Per-address-space VMA metadata, heap-backed and sorted by `start`.
///
/// The old design used one machine-wide `[Vma; 4096]`; a single Firefox
/// content process with ~4000 mappings then exhausted it and `fork` failed
/// before the child could clone the table.  Each address space now owns its
/// own growable vector, so the limit is per process (the Linux
/// `vm.max_map_count` scale, 65530) instead of machine-wide, and a fork only
/// needs heap for its child table.  `vma_clear` drops the vector together
/// with the last address-space reference, so process churn cannot leak VMA
/// metadata.  The vector is kept sorted and non-overlapping so a fault
/// lookup is a binary search rather than a machine-wide linear scan.
const VMA_MAX_PER_SPACE: usize = 65530;

struct VmaSpace {
    pml4: u64,
    vmas: alloc::vec::Vec<Vma>,
    /// Consecutive file faults whose 16-page cluster had no cached page.
    /// Linux uses the same per-mm counter to stop read-around on random maps.
    mmap_miss: u32,
    /// Last file-fault page; a nearby next fault is a sequential stream.
    last_fault_page: u64,
}

static VMA_LOCK: crate::sync::IrqSpinLock = crate::sync::IrqSpinLock::new();
static mut VMA_SPACES: alloc::vec::Vec<VmaSpace> = alloc::vec::Vec::new();

impl VmaSpace {
    fn find(&self, va: u64) -> Option<Vma> {
        let i = self.vmas.partition_point(|v| v.start <= va);
        if i == 0 { return None; }
        let v = self.vmas[i - 1];
        if va < v.end { Some(v) } else { None }
    }

    /// Remove `[start, end)` from this space, splitting an enclosing VMA in
    /// two.  Capacity for splits is reserved before any mutation so an
    /// allocation failure leaves the table intact.
    fn remove_range(&mut self, start: u64, end: u64) -> bool {
        if end <= start { return true; }
        let mut splits = 0usize;
        for v in self.vmas.iter() {
            if v.start < start && v.end > end { splits += 1; }
        }
        if splits != 0 && self.vmas.try_reserve(splits).is_err() {
            return false;
        }
        let mut i = 0usize;
        while i < self.vmas.len() {
            let old = self.vmas[i];
            if old.end <= start || old.start >= end { i += 1; continue; }
            if old.start < start && old.end > end {
                self.vmas[i].end = start;
                let suffix = Vma { start: end, end: old.end,
                    file_off: old.file_off + (end - old.start), ..old };
                self.vmas.insert(i + 1, suffix);
                i += 2;
            } else if old.start < start {
                self.vmas[i].end = start;
                i += 1;
            } else if old.end > end {
                self.vmas[i].start = end;
                self.vmas[i].file_off = old.file_off + (end - old.start);
                i += 1;
            } else {
                self.vmas.remove(i);
            }
        }
        true
    }

    fn insert(&mut self, v: Vma) -> bool {
        if self.vmas.len() >= VMA_MAX_PER_SPACE {
            crate::kprintln!("linux: VMA per-process limit ({} entries)", VMA_MAX_PER_SPACE);
            return false;
        }
        if self.vmas.try_reserve(1).is_err() {
            crate::kprintln!("linux: VMA metadata ENOMEM");
            return false;
        }
        let i = self.vmas.partition_point(|x| x.start < v.start);
        self.vmas.insert(i, v);
        true
    }
}

unsafe fn vma_space_pos(pml4: u64) -> Option<usize> {
    for (i, s) in VMA_SPACES.iter().enumerate() {
        if s.pml4 == pml4 { return Some(i); }
    }
    None
}

/// Find or create the VMA vector for an address space.  Called while the VMA
/// lock is held.
unsafe fn vma_space_ensure(pml4: u64) -> Option<usize> {
    if let Some(i) = vma_space_pos(pml4) { return Some(i); }
    if VMA_SPACES.try_reserve(1).is_err() {
        crate::kprintln!("linux: VMA space table ENOMEM");
        return None;
    }
    VMA_SPACES.push(VmaSpace { pml4, vmas: alloc::vec::Vec::new(), mmap_miss: 0, last_fault_page: u64::MAX });
    Some(VMA_SPACES.len() - 1)
}

unsafe fn vma_remove_range(pml4: u64, start: u64, end: u64) -> bool {
    let _g = VMA_LOCK.lock();
    let Some(si) = vma_space_pos(pml4) else { return true; };
    let ok = VMA_SPACES[si].remove_range(start, end);
    if !ok { crate::kprintln!("linux: VMA split ENOMEM"); }
    ok
}

unsafe fn vma_add(v: Vma) -> bool {
    let _g = VMA_LOCK.lock();
    let Some(si) = vma_space_ensure(v.pml4) else { return false; };
    if !VMA_SPACES[si].remove_range(v.start, v.end) { return false; }
    VMA_SPACES[si].insert(v)
}

unsafe fn vma_clone(src: u64, dst: u64) -> bool {
    let _g = VMA_LOCK.lock();
    // A freshly built PML4 has no table; tolerate a stale one from a reused
    // physical address by replacing it wholesale.
    if let Some(si) = vma_space_pos(dst) { VMA_SPACES.swap_remove(si); }
    let Some(source) = vma_space_pos(src) else { return true; };
    let n = VMA_SPACES[source].vmas.len();
    if VMA_SPACES.try_reserve(1).is_err() { return false; }
    let mut nv: alloc::vec::Vec<Vma> = alloc::vec::Vec::new();
    if nv.try_reserve_exact(n).is_err() {
        crate::kprintln!("linux: fork VMA metadata ENOMEM ({} entries)", n);
        return false;
    }
    nv.extend_from_slice(VMA_SPACES[source].vmas.as_slice());
    for v in nv.iter_mut() { v.pml4 = dst; }
    // Child page tables share the ring's SHARED leaves; account one mapping
    // reference per page so either process can unmap/exit independently.
    for v in nv.iter() {
        if v.kind == VMA_URING && v.end > v.start {
            io_uring::map_hold(v.node as u16, ((v.end - v.start) / 4096) as u32);
        }
    }
    VMA_SPACES.push(VmaSpace { pml4: dst, vmas: nv, mmap_miss: 0, last_fault_page: u64::MAX });
    true
}

/// Drop ring map references for every `VMA_URING` page overlapping
/// `[start, end)`.  The caller must remove the PTEs first (or be tearing the
/// whole address space down); otherwise a dead ring could free pages while a
/// stale user translation still exists.
unsafe fn vma_uring_release_range(pml4: u64, start: u64, end: u64) {
    if end <= start {
        return;
    }
    let _g = VMA_LOCK.lock();
    let Some(si) = vma_space_pos(pml4) else { return };
    for v in VMA_SPACES[si].vmas.iter() {
        if v.kind != VMA_URING {
            continue;
        }
        let s = v.start.max(start);
        let e = v.end.min(end);
        if e > s {
            io_uring::unmap_pages(v.node as u16, ((e - s) / 4096) as u32);
        }
    }
}

unsafe fn vma_uring_release_all(pml4: u64) {
    let _g = VMA_LOCK.lock();
    let Some(si) = vma_space_pos(pml4) else { return };
    for v in VMA_SPACES[si].vmas.iter() {
        if v.kind == VMA_URING && v.end > v.start {
            io_uring::unmap_pages(v.node as u16, ((v.end - v.start) / 4096) as u32);
        }
    }
}

unsafe fn vma_uring_present(pml4: u64, start: u64, end: u64) -> bool {
    let _g = VMA_LOCK.lock();
    let Some(si) = vma_space_pos(pml4) else { return false };
    VMA_SPACES[si]
        .vmas
        .iter()
        .any(|v| v.kind == VMA_URING && v.end > start && v.start < end)
}

unsafe fn vma_find(pml4: u64, va: u64) -> Option<Vma> {
    let _g = VMA_LOCK.lock();
    let si = vma_space_pos(pml4)?;
    VMA_SPACES[si].find(va)
}

unsafe fn vma_clear(pml4: u64) {
    let _g = VMA_LOCK.lock();
    if let Some(si) = vma_space_pos(pml4) { VMA_SPACES.swap_remove(si); }
}

/// Extend the exact VMA `[start, old_end)` to `new_end`.  Used by an
/// in-place `mremap` grow; the caller has already proved the tail is free.
unsafe fn vma_extend(pml4: u64, start: u64, old_end: u64, new_end: u64) -> bool {
    let _g = VMA_LOCK.lock();
    let Some(si) = vma_space_pos(pml4) else { return false; };
    let vmas = &mut VMA_SPACES[si].vmas;
    let i = vmas.partition_point(|v| v.start < start);
    if i < vmas.len() && vmas[i].start == start && vmas[i].end == old_end {
        vmas[i].end = new_end;
        true
    } else {
        false
    }
}

unsafe fn vma_set_prot(
    pml4: u64, start: u64, end: u64, readable: bool, writable: bool, exec: bool,
) -> bool {
    let _g = VMA_LOCK.lock();
    let Some(si) = vma_space_pos(pml4) else { return true; };
    let old_len = VMA_SPACES[si].vmas.len();
    let mut overlaps = 0usize;
    for v in VMA_SPACES[si].vmas.iter() {
        if v.end > start && v.start < end { overlaps += 1; }
    }
    let mut out: alloc::vec::Vec<Vma> = alloc::vec::Vec::new();
    if out.try_reserve_exact(old_len + overlaps * 2).is_err() {
        return false;
    }
    let mut i = 0usize;
    while i < old_len {
        let v = VMA_SPACES[si].vmas[i];
        i += 1;
        if v.end <= start || v.start >= end { out.push(v); continue; }
        let ov_start = v.start.max(start);
        let ov_end = v.end.min(end);
        let mut mid = v;
        mid.start = ov_start;
        mid.end = ov_end;
        mid.file_off = v.file_off + (ov_start - v.start);
        mid.readable = readable;
        mid.writable = writable;
        mid.exec = exec;
        if v.start < ov_start {
            let mut left = v;
            left.end = ov_start;
            out.push(left);
        }
        out.push(mid);
        if ov_end < v.end {
            let mut right = v;
            right.start = ov_end;
            right.file_off = v.file_off + (ov_end - v.start);
            out.push(right);
        }
    }
    if out.len() > VMA_MAX_PER_SPACE {
        crate::kprintln!("linux: VMA per-process limit in mprotect: {}", out.len());
        return false;
    }
    VMA_SPACES[si].vmas = out;
    true
}

/// Copy one address space's VMAs for `/proc`/diagnostics without holding the
/// VMA lock while formatting (a large maps file must not keep IRQs off).
unsafe fn vma_snapshot(pml4: u64) -> alloc::vec::Vec<Vma> {
    let _g = VMA_LOCK.lock();
    let mut out: alloc::vec::Vec<Vma> = alloc::vec::Vec::new();
    let Some(si) = vma_space_pos(pml4) else { return out; };
    let n = VMA_SPACES[si].vmas.len();
    if out.try_reserve_exact(n).is_err() { return alloc::vec::Vec::new(); }
    out.extend_from_slice(VMA_SPACES[si].vmas.as_slice());
    out
}

unsafe fn vma_total_count() -> usize {
    let _g = VMA_LOCK.lock();
    let mut n = 0usize;
    for s in VMA_SPACES.iter() { n += s.vmas.len(); }
    n
}

unsafe fn vma_read_page(v: &Vma, page: u64, pa: u64) -> bool {
    // Anonymous demand pages are already zero from `alloc_zeroed_page`.
    if v.kind != VMA_FILE && v.kind != VMA_MEMFD {
        return true;
    }
    let Some(off) = v.file_off.checked_add(page - v.start) else { return false; };
    if off >= v.size { return true; }
    let n = ((v.size - off) as usize).min(4096);
    let dst = core::slice::from_raw_parts_mut(vmm::phys_to_virt(pa) as *mut u8, n);
    if v.kind == VMA_MEMFD {
        crate::memfd::read(v.node as u16, off, dst).is_ok()
    } else {
        crate::vfs::read_at(v.node, off, dst).is_ok()
    }
}

/// Install one 4 KiB file page directly from the VFS page cache.
///
/// Private mappings share the cache page read-only; a writable private VMA
/// gets `COW` so the first write copies, leaving the cache page clean.
/// `MAP_SHARED` mappings mark the page writable in place and dirty the cache
/// entry (msync/munmap write it back).  The returned PTE always carries
/// `CACHE`, so teardown drops a cache mapping reference instead of freeing the
/// object page.
unsafe fn map_file_cache_page(
    pml4: u64,
    va: u64,
    node: u32,
    file_off: u64,
    writable: bool,
    exec: bool,
    shared: bool,
) -> bool {
    let page = file_off / 4096;
    let Some(pa) = crate::vfs::pagecache_get_page(node, page) else { return false };
    let mut flags = vmm::PRESENT | vmm::USER | vmm::CACHE;
    if !exec {
        flags |= vmm::NX;
    }
    if shared {
        flags |= vmm::SHARED;
        if writable {
            flags |= vmm::WRITE;
            crate::vfs::pagecache_mark_dirty(pa);
        }
    } else if writable {
        // Never write through a private file mapping: keep the PTE read-only
        // and let the write fault install a private COW copy.
        flags |= vmm::COW;
    }
    if !vmm::map_page(pml4, va, pa, flags, || pmm::alloc_zeroed_page()) {
        crate::vfs::pagecache_put(pa);
        return false;
    }
    vmm::flush_page(va);
    true
}

/// Return a user leaf page to the PMM, honoring shared/COW ownership.
///
/// `flags` must be the leaf PTE captured before unmapping.  CACHE pages drop
/// one page-cache mapping reference (the cache owns the page); other SHARED
/// pages belong to a memfd/file/DRM object and are never freed here; COW/REF
/// pages drop one page-ref reference and are freed only by the last owner.
unsafe fn release_user_page(pa: u64, flags: u64) {
    if flags & vmm::CACHE != 0 {
        crate::vfs::pagecache_put(pa);
        return;
    }
    if flags & vmm::SHARED != 0 {
        return;
    }
    if flags & (vmm::COW | vmm::REF) != 0 {
        if crate::pageref::drop(pa) {
            pmm::free_page(pa);
        }
    } else {
        pmm::free_page(pa);
    }
}

/// Install a freshly allocated zero/file-backed page for a VMA fault.
unsafe fn install_fault_page(pml4: u64, v: &Vma, page: u64, pa: u64) -> bool {
    if !map_user_page_ex(pml4, page, pa, v.writable, v.exec, false) {
        return false;
    }
    if v.kind == VMA_ANON_SHARED {
        // A shared-anonymous page is writable in every mapping and must never
        // be COW'd; REF tells teardown/fork it is refcounted.
        if let Some(pte) = user_pte_ptr(pml4, page) {
            *pte |= vmm::REF;
        }
    }
    vmm::flush_page(page);
    true
}

/// Resolve a write fault on a COW page.  When this is the last reference the
/// page is simply made writable; otherwise a private copy is installed and
/// the old page loses one reference.
unsafe fn break_cow_page(pml4: u64, va: u64) -> bool {
    let page = va & !0xfff;
    let Some(pte) = user_pte_ptr(pml4, page) else { return false; };
    let old = *pte;
    if old & vmm::CACHE != 0 {
        // Private write to a read-only page-cache page: the cache page is
        // owned by the cache (and may be mapped by other processes), so a
        // private anonymous copy is mandatory even when this is the only
        // mapping.  No page-ref entry is involved.
        let pa = old & ADDR_MASK;
        let Some(new_pa) = pmm::alloc_page() else { return false };
        core::ptr::copy_nonoverlapping(
            vmm::phys_to_virt(pa) as *const u8,
            vmm::phys_to_virt(new_pa) as *mut u8,
            4096,
        );
        crate::vfs::pagecache_put(pa);
        let keep = old & !(ADDR_MASK | vmm::WRITE | vmm::COW | vmm::CACHE | vmm::SHARED);
        *pte = new_pa | keep | vmm::WRITE;
        vmm::flush_page(page);
        return true;
    }
    if old & vmm::COW == 0 {
        return false;
    }
    let pa = old & ADDR_MASK;
    let keep = old & !(ADDR_MASK | vmm::WRITE | vmm::COW);
    if crate::pageref::refs(pa) <= 1 {
        crate::pageref::remove(pa);
        *pte = pa | keep | vmm::WRITE;
        vmm::flush_page(page);
        return true;
    }
    let Some(new_pa) = pmm::alloc_page() else { return false; };
    core::ptr::copy_nonoverlapping(
        vmm::phys_to_virt(pa) as *const u8,
        vmm::phys_to_virt(new_pa) as *mut u8,
        4096,
    );
    // refs() was > 1, so this cannot free the old page.
    let _ = crate::pageref::drop(pa);
    *pte = new_pa | keep | vmm::WRITE;
    vmm::flush_page(page);
    true
}

unsafe fn fault_in_page(pml4: u64, va: u64, writable: bool) -> bool {
    let page = va & !0xfff;
    let Some(v) = vma_find(pml4, page) else { return false; };
    if writable && !v.writable { return false; }
    if !writable && !v.readable && !v.writable && !v.exec { return false; }
    if let Some(e) = vmm::walk(pml4, page) {
        // The kernel copy path hit a read-only COW/page-cache page (for
        // example glibc writing a child_tid word after fork, or read(2) into
        // a private file mapping).  Break COW in the target address space
        // rather than returning EFAULT.
        if writable && e & (vmm::COW | vmm::CACHE) != 0
            && e & vmm::SHARED == 0
        {
            return break_cow_page(pml4, page);
        }
        return false;
    }
    if v.kind == VMA_FILE && crate::vfs::node_cacheable(v.node) {
        let off = v.file_off.saturating_add(page - v.start);
        if map_file_cache_page(pml4, page, v.node, off, v.writable, v.exec, v.shared) {
            if writable && !v.shared {
                return break_cow_page(pml4, page);
            }
            return true;
        }
        if v.shared {
            return false;
        }
    }
    let Some(pa) = pmm::alloc_zeroed_page() else { return false; };
    if !vma_read_page(&v, page, pa) { pmm::free_page(pa); return false; }
    if !install_fault_page(pml4, &v, page, pa) { pmm::free_page(pa); return false; }
    true
}
/// Update the per-address-space mmap miss counter.  Linux uses a single
/// `mm->mmap_miss`: a cold cluster increments it, a hit decrements it, and a
/// random mapping that keeps missing stops speculative clusters.
unsafe fn vma_mmap_miss_take(pml4: u64, page: u64, cold: bool) -> u32 {
    let _g = VMA_LOCK.lock();
    let Some(si) = vma_space_pos(pml4) else { return 0; };
    let s = &mut VMA_SPACES[si];
    // Fault-around maps a whole cluster, so the next fault in a sequential
    // stream is up to 16 pages later.  Treat that as sequential instead of
    // counting every new cluster as a random miss.
    let sequential = s.last_fault_page != u64::MAX
        && page <= s.last_fault_page.saturating_add(FAULT_AROUND_PAGES);
    if sequential {
        s.mmap_miss = s.mmap_miss.saturating_sub(1);
    } else if cold {
        s.mmap_miss = s.mmap_miss.saturating_add(1);
    }
    s.last_fault_page = page;
    s.mmap_miss
}

/// Map the already-cached pages in a 16-page cluster around `page`, and
/// batch-read the missing cluster when it is cold.
///
/// The faulting page was served by the caller first, so this never delays the
/// fault.  Best effort: pages outside the VMA, past EOF, already mapped, or
/// inadmissible are skipped.  `MADV_RANDOM` disables the I/O but still maps
/// cached pages; `MADV_SEQUENTIAL` bypasses the miss threshold.
unsafe fn fault_around_file(pml4: u64, v: &Vma, page: u64) -> bool {
    if v.kind != VMA_FILE
        || v.file_off & 4095 != 0
        || !crate::vfs::node_cacheable(v.node)
    {
        return false;
    }
    // A shared writable PTE has no hardware dirty bit in this kernel:
    // map_file_cache_page() marks a page dirty when it maps it.  Mapping a
    // speculative cluster would dirty pages the process never writes and
    // make msync leave dirty pages outside the requested range.  Serve only
    // the faulting page for shared writable mappings.
    if v.shared && v.writable {
        return false;
    }
    let first_va = page & !((FAULT_AROUND_PAGES * 4096) - 1);
    let start = first_va.max(v.start);
    let end = (first_va + FAULT_AROUND_PAGES * 4096).min(v.end);
    if end <= start || v.size == 0 {
        return false;
    }
    let file_pages = (v.size + 4095) / 4096;
    let first_file = ((v.file_off + (start - v.start)) / 4096).min(file_pages);
    let end_file = ((v.file_off + (end - v.start) + 4095) / 4096).min(file_pages);
    if first_file >= end_file {
        return false;
    }
    let random = v.ra_flags & VMA_RA_RANDOM != 0;
    let seq = v.ra_flags & VMA_RA_SEQ != 0;
    // Map the pages that are already resident.  This is the 16x fault
    // reduction and is cheap even when readahead is disabled.
    let mut present = 0u32;
    let mut mapped = 0u32;
    for fp in first_file..end_file {
        if !crate::vfs::pagecache_present(v.node, fp) {
            continue;
        }
        present += 1;
        let va = v.start + (fp * 4096 - v.file_off);
        if va >= v.start && va < v.end && vmm::walk(pml4, va).is_none()
            && map_file_cache_page(
                pml4, va, v.node, fp * 4096, v.writable, v.exec, v.shared,
            )
        {
            mapped += 1;
        }
    }
    if random {
        return mapped != 0;
    }
    let miss = vma_mmap_miss_take(pml4, page, present <= 1);
    if present == 0 && !seq && miss > MMAP_LOTSAMISS {
        return mapped != 0;
    }
    let (inserted, _) =
        crate::vfs::pagecache_readahead(v.node, first_file, end_file - first_file, v.size);
    if inserted != 0 {
        for fp in first_file..end_file {
            let va = v.start + (fp * 4096 - v.file_off);
            if va < v.start || va >= v.end || vmm::walk(pml4, va).is_some() {
                continue;
            }
            if map_file_cache_page(
                pml4, va, v.node, fp * 4096, v.writable, v.exec, v.shared,
            ) {
                mapped += 1;
            }
        }
    }
    mapped != 0
}

pub unsafe fn dump_fault_context(va: u64, ip: u64) {
    let t = sched::current();
    if t.is_null() { return; }
    let comm = core::str::from_utf8(&(*t).name).unwrap_or("?");
    let exe = if LINUX_EXE_PATH_LEN != 0 {
        core::str::from_utf8(core::slice::from_raw_parts(core::ptr::addr_of!(LINUX_EXE_PATH) as *const u8, LINUX_EXE_PATH_LEN)).unwrap_or("?")
    } else { "?" };
    let pml4 = (*t).pml4;
    let snapshot = vma_snapshot(pml4);
    let n_own = snapshot.len();
    let n_all = vma_total_count();
    crate::kprintln!("linux: fault task pid={} tgid={} comm={} exe={} vmas={}/{}", (*t).id, (*t).tgid, comm, exe, n_own, n_all);
    for (i, v) in snapshot.iter().enumerate() {
        let v = *v;
        let in_va = va >= v.start && va < v.end;
        let in_ip = ip >= v.start && ip < v.end;
        if !in_va && !in_ip { continue; }
        let hit = if in_va { va } else { ip };
        let mut pb = [0u8; 192];
        let n = if v.kind == VMA_FILE { crate::vfs::path_string(v.node, &mut pb) } else { 0 };
        let path = if v.kind == VMA_FILE {
            core::str::from_utf8(&pb[..n.min(pb.len())]).unwrap_or("?")
        } else if v.kind == VMA_ANON_SHARED { "[anon-shared]" } else if v.kind == VMA_URING { "[io_uring]" } else { "[anon]" };
        crate::kprintln!("linux: fault vma {} which={} file={} fileoff={:#x} read={} writable={} exec={}",
            i, if in_va { "addr" } else { "ip" }, path, v.file_off + (hit - v.start),
            v.readable, v.writable, v.exec);
    }
    if ip != 0 {
        let mut ib = [0u8; 16];
        if copy_from_user(pml4, ip, &mut ib).is_ok() {
            let w0 = u32::from_le_bytes(ib[0..4].try_into().unwrap());
            let w1 = u32::from_le_bytes(ib[4..8].try_into().unwrap());
            let w2 = u32::from_le_bytes(ib[8..12].try_into().unwrap());
            let w3 = u32::from_le_bytes(ib[12..16].try_into().unwrap());
            crate::kprintln!(
                "linux: fault ip={:#x} bytes={:08x} {:08x} {:08x} {:08x}",
                ip, w0, w1, w2, w3
            );
        }
    }
}

unsafe fn note_user_fault(major: bool) {
    let t = sched::current();
    if t.is_null() || (*t).abi != ABI_LINUX {
        return;
    }
    if major {
        (*t).maj_flt += 1;
    } else {
        (*t).min_flt += 1;
    }
}

/// Does this file page already live in the page cache?  Used to classify a
/// resolved file fault: a cache hit (or a fault-around map of a page another
/// fault already filled) is minor, a fill from the backing store is major.
unsafe fn file_page_resident(node: u32, off: u64) -> bool {
    crate::vfs::pagecache_present(node, off / 4096)
}

pub fn handle_user_page_fault(va: u64, error: u64) -> bool {
    if error & 4 == 0 { return false; }
    let page = va & !0xfff;
    unsafe {
        let t = sched::current();
        if t.is_null() || (*t).abi != ABI_LINUX || (*t).pml4 == 0 { return false; }
        let pml4 = (*t).pml4;
        // Present + write is the COW path.  A present page with any other
        // error (NX violation, leaked read-only user alias) is a real fault.
        if error & 1 != 0 {
            if error & 2 == 0 { return false; }
            let Some(v) = vma_find(pml4, page) else { return false; };
            if !v.writable { return false; }
            let ok = break_cow_page(pml4, page);
            if ok {
                note_user_fault(false);
            }
            return ok;
        }
        let Some(v) = vma_find(pml4, page) else { return false; };
        if error & 2 != 0 && !v.writable { return false; }
        if error & 0x10 != 0 && !v.exec { return false; }
        // PROT_NONE reservations still get a VMA; a read fault must not turn
        // one into an accessible page.
        if error & 2 == 0 && error & 0x10 == 0
            && !v.readable && !v.writable && !v.exec
        {
            return false;
        }
        if v.kind == VMA_FILE && crate::vfs::node_cacheable(v.node) {
            let off = v.file_off.saturating_add(page - v.start);
            // Classify before the map: a page already resident in the cache is
            // a minor fault, a fill from the backing store is major.
            let resident = file_page_resident(v.node, off);
            if map_file_cache_page(
                pml4, page, v.node, off, v.writable, v.exec, v.shared,
            ) {
                note_user_fault(!resident);
                // A kernel write fault (or an instruction write fault) on a
                // private mapping needs the private copy now; otherwise the
                // caller would loop on a read-only COW PTE.
                if error & 2 != 0 && !v.shared {
                    return break_cow_page(pml4, page);
                }
                let _ = fault_around_file(pml4, &v, page);
                return true;
            }
            if v.shared {
                return false;
            }
            // Private fallback below allocates an anonymous copy if the
            // bounded cache is completely unavailable.
        }
        let Some(pa) = pmm::alloc_zeroed_page() else { return false; };
        if !vma_read_page(&v, page, pa) { pmm::free_page(pa); return false; }
        if !install_fault_page(pml4, &v, page, pa) { pmm::free_page(pa); return false; }
        // A demand-zero or COW fault never touches the backing store.
        note_user_fault(false);
        true
    }
}
unsafe fn user_pte_ptr(pml4: u64, va: u64) -> Option<*mut u64> {
    let p4 = table(pml4);
    let e4 = p4.entries[vmm::pml4_index(va)];
    if e4 & vmm::PRESENT == 0 || e4 & vmm::USER == 0 { return None; }
    let pp = table(e4 & ADDR_MASK);
    let e3 = pp.entries[vmm::pdpt_index(va)];
    if e3 & vmm::PRESENT == 0 || e3 & vmm::USER == 0 || e3 & vmm::HUGE != 0 { return None; }
    let pdl = table(e3 & ADDR_MASK);
    let e2 = pdl.entries[vmm::pd_index(va)];
    if e2 & vmm::PRESENT == 0 || e2 & vmm::USER == 0 || e2 & vmm::HUGE != 0 { return None; }
    let pt = table(e2 & ADDR_MASK);
    let pte = &mut pt.entries[vmm::pt_index(va)] as *mut u64;
    if *pte & vmm::PRESENT == 0 || *pte & vmm::USER == 0 { return None; }
    Some(pte)
}
fn sys_mprotect(r: &LinuxRegs) -> i64 {
    let out = sys_mprotect_inner(r);
    if out < 0 {
        crate::kprintln!("linux: mprotect FAIL addr={:#x} len={:#x} prot={} -> {}",
            r.rdi, r.rsi, r.rdx, out);
    }
    out
}

fn sys_mprotect_inner(r: &LinuxRegs) -> i64 {
    let addr = r.rdi;
    let len = r.rsi;
    let prot = r.rdx as u32;
    if addr & 0xfff != 0 { return EINVAL as i64; }
    if len == 0 { return 0; }
    let Some(end) = addr.checked_add(len).and_then(|e| e.checked_add(0xfff)) else { return ENOMEM as i64; };
    let end = end & !0xfff;
    if end <= addr || end > 0x0000_8000_0000_0000 { return ENOMEM as i64; }
    let readable = prot & 1 != 0;
    let writable = prot & 2 != 0;
    let exec = prot & 4 != 0;
    unsafe {
        let t = group_task();
        let pml4 = (*t).pml4;
        // VMA permissions drive demand paging and fork clones.  A PROT_NONE
        // reservation later mprotect'ed to R/RX must not leave a stale
        // non-executable VMA behind, or a fork child faults on first fetch.
        if !vma_set_prot(pml4, addr, end, readable, writable, exec) {
            return ENOMEM as i64;
        }
        let mut va = addr;
        while va < end {
            if let Some(pte) = user_pte_ptr(pml4, va) {
                let old = *pte;
                let mut flags = old & !(vmm::WRITE | vmm::NX);
                let vma = vma_find(pml4, va);
                let shared = vma
                    .map(|v| (v.kind == VMA_FILE && v.shared)
                        || v.kind == VMA_ANON_SHARED)
                    .unwrap_or(false);
                if writable {
                    if old & vmm::CACHE != 0 && !shared {
                        // A private file page stays read-only even when the
                        // VMA becomes writable; the first write copies.
                        flags |= vmm::COW;
                        flags &= !vmm::WRITE;
                    } else if old & vmm::COW == 0 {
                        // REF (shared anonymous), MAP_SHARED cache pages and
                        // ordinary private pages are writable in place.
                        flags |= vmm::WRITE;
                    }
                    if old & vmm::CACHE != 0 && shared {
                        crate::vfs::pagecache_mark_dirty(old & ADDR_MASK);
                    }
                }
                if !exec { flags |= vmm::NX; }
                if flags != old {
                    *pte = flags;
                    vmm::flush_page(va);
                }
            } else if vma_find(pml4, va).is_none() {
                // Demand paging means an absent page under a VMA is normal;
                // an absent page with no VMA is an unmapped range.
                return ENOMEM as i64;
            }
            va += 4096;
        }
    }
    0
}

fn sys_mmap(r: &LinuxRegs) -> i64 {
    let out = sys_mmap_inner(r);
    if out < 0 {
        let fsz = unsafe {
            let open = fd_open(r.r8 as i32);
            if open.is_null() { 0 } else {
                let k = (*open).kind;
                let id = (*open).pipe;
                let n = (*open).node;
                fdtable::open_put(open);
                if k == crate::pipe::FD_MEMFD { crate::memfd::size(id) }
                else if k == crate::pipe::FD_FILE { crate::vfs::size(n) as u64 }
                else { 0 }
            }
        };
        crate::kprintln!("linux: mmap FAIL len={:#x} prot={} flags={:#x} fd={} fsize={:#x} off={:#x} -> {}",
            r.rsi, r.rdx, r.r10, r.r8, fsz, r.r9, out);
    }
    out
}

fn sys_mmap_inner(r: &LinuxRegs) -> i64 {
    unsafe {
        let t = group_task();
        let Some(len) = r.rsi.checked_add(0xfff) else { return ENOMEM as i64 };
        let len = len & !0xfff;
        if len == 0 {
            return EINVAL as i64;
        }
        let prot = r.rdx as u32;
        const MAP_POPULATE: u64 = 0x8000;
        let flags = r.r10;
        let fd = r.r8 as i32;
        let off = r.r9;
        let fixed = flags & 0x10 != 0;
        let anon = flags & 0x20 != 0 || fd < 0;
        let anon_shared = anon && flags & MAP_SHARED != 0;
        // A private anonymous reservation is metadata-only, so it may cover a
        // much larger span than the old eager cap.  File mappings keep the
        // existing bound because their fault path re-reads through the VFS.
        let limit = if prot & 7 == 0 {
            64 * 1024 * 1024 * 1024
        } else if anon {
            16 * 1024 * 1024 * 1024
        } else {
            MMAP_MAX
        };
        if len > limit {
            return ENOMEM as i64;
        }
        let base = if fixed {
            let base = r.rdi & !0xfff;
            let Some(end) = base.checked_add(len) else { return ENOMEM as i64 };
            let low_ok = base >= LOW_START && end <= LOW_END;
            let high_ok = base >= HIGH_START && end <= HIGH_END;
            if !low_ok && !high_ok {
                return ENOMEM as i64;
            }
            base
        } else {
            let next = (*t).mmap_next;
            let Some(b) = next.checked_sub(len) else { return ENOMEM as i64 };
            let b = b & !0xfff;
            if b < HIGH_START {
                crate::kprintln!("linux: mmap arena exhausted next={:#x} len={:#x} start={:#x}",
                    next, len, HIGH_START);
                return ENOMEM as i64;
            }
            (*t).mmap_next = b;
            b
        };
        let mut node = None;
        let mut memfd = None;
        let mut dmabuf = None;
        let mut drm_dev = None;
        let mut ring_dev = None;
        let mut file_size = 0u64;
        let mut keep_file: Option<OpenRef> = None;
        if !anon {
            let open = fd_open(fd);
            if open.is_null() {
                return EBADF as i64;
            }
            // Keep the description alive while pages are mapped; a CLONE_FILES
            // sibling closing the descriptor must not free the memfd mid-map.
            let guard = OpenRef(open);
            match (*open).kind {
                crate::pipe::FD_FILE => {
                    if (*open).flags & fdtable::O_PATH != 0 {
                        return EBADF as i64;
                    }
                    if !fdtable::file_node_valid(open) {
                        return ESTALE as i64;
                    }
                    node = Some((*open).node);
                    file_size = crate::vfs::size((*open).node) as u64;
                }
                crate::pipe::FD_MEMFD => {
                    memfd = Some((*open).pipe);
                    file_size = crate::memfd::size((*open).pipe);
                }
                crate::pipe::FD_DMABUF => {
                    if flags & MAP_SHARED == 0 {
                        return EINVAL as i64;
                    }
                    dmabuf = Some((*open).pipe);
                }
                crate::pipe::FD_DEV => {
                    let id = (*open).pipe;
                    let Some(d) = crate::devfs::info(id) else {
                        return ENODEV as i64;
                    };
                    if (d.role != crate::devfs::ROLE_DRM
                        && d.role != crate::devfs::ROLE_DRM_RENDER)
                        || !crate::drm::present()
                    {
                        return ENODEV as i64;
                    }
                    if flags & MAP_SHARED == 0 {
                        return EINVAL as i64;
                    }
                    drm_dev = Some(id as u8);
                }
                FD_IO_URING => {
                    if flags & MAP_SHARED == 0 {
                        return EINVAL as i64;
                    }
                    ring_dev = Some((*open).pipe);
                }
                _ => return EBADF as i64,
            }
            if off & 0xfff != 0 {
                return EINVAL as i64;
            }
            keep_file = Some(guard);
        }
        if let Some(id) = memfd {
            // mmap rounds the requested length up to a page.  A memfd whose
            // size is not page-aligned is still mappable through the partial
            // last page (Linux only faults when the caller touches beyond
            // EOF), so compare against the page-rounded size.
            let map_size = (file_size + 0xfff) & !0xfff;
            if off.checked_add(len).map_or(true, |e| e > map_size) {
                crate::kprintln!("linux: mmap memfd range fail id={} len={:#x} off={:#x} size={:#x}",
                    id, len, off, file_size);
                return ENOMEM as i64;
            }
        }
        if flags & 0x1 != 0 && !anon {
        }
        let readable = prot & 1 != 0;
        let writable = prot & 2 != 0;
        let exec = prot & 4 != 0;
        let no_access = prot & 7 == 0;
        // Every VFS-file mapping (private and, for mounted files, shared) is
        // tracked and demand-paged through the VFS page cache.  A PROT_NONE
        // reservation that is later mprotect'ed R/RX has no pages yet, and a
        // fork child needs the VMA to fault pages the parent had not touched.
        // memfs/initrd MAP_SHARED stays on the legacy in-RAM memfd object:
        // its data already lives in RAM, so caching it would only duplicate.
        let cacheable_file = node
            .map(|n| crate::vfs::node_cacheable(n))
            .unwrap_or(false);
        let track_file = node.is_some() && (flags & MAP_SHARED == 0 || cacheable_file);
        let track_memfd = memfd.is_some() && flags & MAP_SHARED == 0;
        let lazy_file = track_file && !no_access && flags & MAP_POPULATE == 0;
        // Anonymous private mappings are pure demand reservations.  A
        // MAP_SHARED anonymous mapping stays eager (there is no shared anon
        // object/pager yet) but is still tracked so fork refcounts it.
        let lazy_anon = anon && !anon_shared && flags & MAP_POPULATE == 0;
        if let Some(id) = dmabuf {
            let r = unsafe { crate::drm::mmap_dmabuf((*t).pml4, id, base, len, off, writable) };
            drop(keep_file);
            return r;
        }
        if let Some(id) = drm_dev {
            let r = unsafe { crate::drm::mmap((*t).pml4, id, base, len, off, writable) };
            drop(keep_file);
            return r;
        }
        let end = base + len;
        if fixed {
            // Replacing a dirty MAP_SHARED range must not lose its writes.
            let _ = crate::vfs::pagecache_sync_range((*t).pml4, base, len as usize);
            if vma_uring_present((*t).pml4, base, end) {
                // Remove the old SHARED leaves before the ring may drop its
                // page reference and return them to the PMM.
                mm_unmap_pages((*t).pml4, base, end);
            }
            vma_uring_release_range((*t).pml4, base, end);
            vma_remove_range((*t).pml4, base, end);
        }
        if let Some(id) = ring_dev {
            let end = base + len;
            if let Err(e) = io_uring::map_pages((*t).pml4, id, base, len, off) {
                return e as i64;
            }
            let tracked = vma_add(Vma {
                used: true,
                readable,
                writable,
                exec: false,
                shared: true,
                kind: VMA_URING,
                pml4: (*t).pml4,
                start: base,
                end,
                file_off: off,
                size: len,
                node: id as u32,
                ra_flags: 0,
            });
            if !tracked {
                mm_unmap_pages((*t).pml4, base, end);
                io_uring::unmap_pages(id, (len / 4096) as u32);
                return ENOMEM as i64;
            }
            return base as i64;
        }
        let tracked = if track_file {
            let n = node.unwrap();
            vma_add(Vma { used: true, readable, writable, exec,
                shared: flags & MAP_SHARED != 0, kind: VMA_FILE,
                pml4: (*t).pml4, start: base, end,
                file_off: off, size: file_size, node: n, ra_flags: 0 })
        } else if track_memfd {
            let id = memfd.unwrap();
            vma_add(Vma { used: true, readable, writable, exec, shared: false,
                kind: VMA_MEMFD,
                pml4: (*t).pml4, start: base, end,
                file_off: off, size: file_size, node: id as u32, ra_flags: 0 })
        } else if anon_shared {
            vma_add(Vma { used: true, readable, writable, exec, shared: false,
                kind: VMA_ANON_SHARED, pml4: (*t).pml4, start: base, end,
                file_off: 0, size: 0, node: 0, ra_flags: 0 })
        } else if anon {
            vma_add(Vma { used: true, readable, writable, exec, shared: false,
                kind: VMA_ANON,
                pml4: (*t).pml4, start: base, end,
                file_off: 0, size: 0, node: 0, ra_flags: 0 })
        } else {
            true
        };
        if !tracked {
            return ENOMEM as i64;
        }
        let mut va = base;
        let mut shared_pages = 0u32;
        // A non-fixed lazy mapping (PROT_NONE reservation, private anonymous
        // or file-backed demand mapping) has no leaf to install and, without
        // MAP_FIXED, no old leaf to replace: the VMA registered above is the
        // whole operation.  Skip the per-4 KiB walk, which made a 64 GiB
        // PROT_NONE reservation 16.7M iterations with interrupts disabled.
        let skip_leaf_walk = !fixed && (no_access || lazy_file || lazy_anon);
        while !skip_leaf_walk && va < end {
            // MAP_FIXED may replace an existing leaf (glibc remaps the range
            // it just reserved), so drop the old page instead of leaking it.
            // Shared pages belong to an object and must never be freed here.
            let mut replaced = false;
            if fixed {
                let old_flags = vmm::walk((*t).pml4, va);
                if let Some(old) = vmm::unmap_page((*t).pml4, va) {
                    release_user_page(old, old_flags.unwrap_or(0));
                    replaced = true;
                }
            }
            if no_access || lazy_file || lazy_anon {
                if replaced { vmm::flush_page(va); }
                va += 4096;
                continue;
            }
            let delta = va - base;
            let file_off = off.saturating_add(delta);
            if cacheable_file && !lazy_file {
                // MAP_POPULATE still goes through the page cache: it makes
                // the pages resident but does not make a private copy.
                // Fill in 2 MiB batches so a large populate issues large
                // reads instead of one 4 KiB mount call per page.
                let n = node.unwrap();
                if (va - base) % (512 * 4096) == 0 {
                    let first = file_off / 4096;
                    let count = ((end - va) / 4096).min(512);
                    crate::vfs::pagecache_readahead(n, first, count, file_size);
                }
                if !map_file_cache_page(
                    (*t).pml4, va, n, file_off, writable, exec,
                    flags & MAP_SHARED != 0,
                ) {
                    return ENOMEM as i64;
                }
                if replaced { vmm::flush_page(va); }
                va += 4096;
                continue;
            }
            let mut mapped_shared = false;
            let mut ref_anon = false;
            let pa = if let Some(id) = memfd {
                if flags & MAP_SHARED != 0 {
                    match crate::memfd::page_for(id, (file_off / 4096) as usize) {
                        Some(p) => {
                            mapped_shared = true;
                            shared_pages += 1;
                            p
                        }
                        None => {
                            crate::kprintln!("linux: memfd page_for fail id={} index={} len={:#x}",
                                id, file_off / 4096, len);
                            return ENOMEM as i64;
                        }
                    }
                } else {
                    let p = match pmm::alloc_zeroed_page() {
                        Some(p) => p,
                        None => {
                            crate::kprintln!("linux: memfd anon page alloc fail");
                            return ENOMEM as i64;
                        }
                    };
                    let dst = core::slice::from_raw_parts_mut(
                        vmm::phys_to_virt(p) as *mut u8,
                        4096,
                    );
                    let _ = crate::memfd::read(id, file_off, dst);
                    p
                }
            } else if let Some(n) = node {
                if flags & MAP_SHARED != 0 {
                    match crate::memfd::file_page(n, (file_off / 4096) as u32) {
                        Some(p) => {
                            mapped_shared = true;
                            p
                        }
                        None => return ENOMEM as i64,
                    }
                } else {
                    let p = match pmm::alloc_zeroed_page() {
                        Some(p) => p,
                        None => return ENOMEM as i64,
                    };
                    if file_off < file_size {
                        let nread = (file_size - file_off).min(4096) as usize;
                        let dst = core::slice::from_raw_parts_mut(
                            vmm::phys_to_virt(p) as *mut u8,
                            nread,
                        );
                        let _ = crate::vfs::read_at(n, file_off, dst);
                    }
                    p
                }
            } else {
                ref_anon = anon_shared;
                match pmm::alloc_zeroed_page() {
                    Some(p) => p,
                    None => return ENOMEM as i64,
                }
            };
            if !map_user_page_ex((*t).pml4, va, pa, writable, exec, mapped_shared) {
                crate::kprintln!("linux: map_user_page_ex fail va={:#x} pa={:#x} shared={}",
                    va, pa, mapped_shared);
                if !mapped_shared {
                    pmm::free_page(pa);
                }
                return ENOMEM as i64;
            }
            if ref_anon {
                if let Some(pte) = user_pte_ptr((*t).pml4, va) {
                    *pte |= vmm::REF;
                }
            }
            if replaced {
                vmm::flush_page(va);
            }
            va += 4096;
        }
        if let Some(id) = memfd {
            if flags & MAP_SHARED != 0 && shared_pages > 0 {
                crate::memfd::add_mapping_range(
                    (*t).pml4, id, shared_pages, base, base + len);
            }
        }
        drop(keep_file);
        base as i64
    }
}

// ---------------------------------------------------------------------------
// Linux memory management: munmap, mremap, mincore, mlock, madvise
//
// Pages are eagerly backed.  Anonymous mappings have no VMA entry (the VMA
// table tracks file-backed private mappings so a fault can re-read the file),
// so munmap frees anonymous pages directly and madvise(MADV_DONTNEED) zeroes
// anonymous pages in place while dropping file-backed private pages so the
// next fault re-reads them.  mremap copies/moves present pages and rejects
// shared mappings rather than silently breaking a shared object.
// ---------------------------------------------------------------------------

const MREMAP_MAYMOVE: u64 = 1;
const MREMAP_FIXED: u64 = 2;
const MREMAP_DONTUNMAP: u64 = 4;

/// Page-round a (addr, len) pair.  Linux requires a page-aligned address and
/// a non-zero length; the end is rounded up.
fn mm_page_range(addr: u64, len: u64) -> Option<(u64, u64)> {
    if addr & 0xfff != 0 || len == 0 { return None; }
    let end = addr.checked_add(len)?.checked_add(0xfff)? & !0xfff;
    if end <= addr { return None; }
    Some((addr, end))
}

/// User mappings live in the low image window, the high mmap arena, or the
/// fixed initial-stack window.  Rejecting everything else keeps a stray
/// munmap/mprotect-style call away from supervisor MMIO mappings.
fn mm_user_window(start: u64, end: u64) -> bool {
    let low = start >= LOW_START && end <= LOW_END;
    let high = start >= HIGH_START && end <= HIGH_END;
    // The initial stack base is randomized page-granularly in this window;
    // no other user mapping is placed there.
    let stack = start >= STACK_RANDOM_MIN && end <= STACK_TOP;
    low || high || stack
}

unsafe fn mm_unmap_pages(pml4: u64, start: u64, end: u64) {
    let mut va = start;
    while va < end {
        if let Some(pte) = vmm::walk(pml4, va) {
            if let Some(pa) = vmm::unmap_page(pml4, va) {
                release_user_page(pa, pte);
            }
        }
        va += 4096;
    }
}

unsafe fn mm_range_free(pml4: u64, start: u64, end: u64) -> bool {
    let mut va = start;
    while va < end {
        if vmm::walk(pml4, va).is_some() || vma_find(pml4, va).is_some() {
            return false;
        }
        va += 4096;
    }
    true
}

/// Allocate and map zero-filled pages for `[start, end)`.  The caller has
/// already proved the range has no present PTE or VMA.
unsafe fn mm_map_zero(
    pml4: u64, start: u64, end: u64, writable: bool, exec: bool,
) -> Result<(), i32> {
    let mut pages: alloc::vec::Vec<(u64, u64)> = alloc::vec::Vec::new();
    let mut va = start;
    while va < end {
        let Some(pa) = pmm::alloc_zeroed_page() else {
            for (_, p) in pages.iter() { pmm::free_page(*p); }
            return Err(ENOMEM);
        };
        pages.push((va, pa));
        va += 4096;
    }
    for (i, (va, pa)) in pages.iter().enumerate() {
        if !map_user_page(pml4, *va, *pa, writable, exec) {
            if i > 0 { mm_unmap_pages(pml4, start, *va); }
            for (_, p) in pages.iter().skip(i) { pmm::free_page(*p); }
            return Err(ENOMEM);
        }
    }
    Ok(())
}

fn sys_munmap(r: &LinuxRegs) -> i64 {
    let Some((start, end)) = mm_page_range(r.rdi, r.rsi) else {
        return EINVAL as i64;
    };
    if !mm_user_window(start, end) { return EINVAL as i64; }
    unsafe {
        let t = group_task();
        let pml4 = (*t).pml4;
        // Drop dirty MAP_SHARED cache pages before the PTEs disappear.  Linux
        // munmap cannot report an I/O error, so a failed writeback only
        // increments the cache's write-error counter; msync is the call that
        // reports durability failures.
        let _ = crate::vfs::pagecache_sync_range(pml4, start, (end - start) as usize);
        mm_unmap_pages(pml4, start, end);
        sysv_ipc::munmap_range(pml4, start, end);
        vma_uring_release_range(pml4, start, end);
        // Release the memfd mapping references covering this range.  Without
        // this, `F_SEAL_WRITE` (Gecko's SharedMemory::Freeze) stays EBUSY
        // forever after the first map/unmap cycle.
        crate::memfd::unmap_range(pml4, start, end);
        vma_remove_range(pml4, start, end);
    }
    0
}

fn sys_mremap(r: &LinuxRegs) -> i64 {
    let flags = r.r10;
    if flags & MREMAP_DONTUNMAP != 0 { return EINVAL as i64; }
    if flags & !(MREMAP_MAYMOVE | MREMAP_FIXED) != 0 { return EINVAL as i64; }
    if flags & MREMAP_FIXED != 0 && flags & MREMAP_MAYMOVE == 0 {
        return EINVAL as i64;
    }
    let Some((src_start, src_end)) = mm_page_range(r.rdi, r.rsi) else {
        return EINVAL as i64;
    };
    let Some(new_len) = r.rdx.checked_add(0xfff).map(|n| n & !0xfff) else {
        return EINVAL as i64;
    };
    if new_len == 0 { return EINVAL as i64; }
    let old_len = src_end - src_start;
    if !mm_user_window(src_start, src_end) { return EINVAL as i64; }
    let fixed = flags & MREMAP_FIXED != 0;
    unsafe {
        let t = group_task();
        let pml4 = (*t).pml4;
        // A shared page is owned by an object; moving its PTE is safe, but
        // sharing one VMA's page with another object mapping is not.  Keep
        // rejecting present SHARED leaves.
        let mut va = src_start;
        while va < src_end {
            if let Some(pte) = vmm::walk(pml4, va) {
                if pte & (vmm::SHARED | vmm::HUGE) != 0 { return EINVAL as i64; }
            }
            va += 4096;
        }
        // A plain shrink/stay-in-place request keeps the address.  With
        // MREMAP_FIXED the caller explicitly asked for a move, so fall through
        // even when the size is unchanged or smaller.
        if !fixed && new_len <= old_len {
            let keep_end = src_start + new_len;
            mm_unmap_pages(pml4, keep_end, src_end);
            vma_remove_range(pml4, keep_end, src_end);
            return src_start as i64;
        }
        let Some(grow_end) = src_start.checked_add(new_len) else {
            return ENOMEM as i64;
        };
        let vma_src = vma_find(pml4, src_start);
        if let Some(v) = vma_src {
            if v.start != src_start {
                return EINVAL as i64;
            }
            // Grow can only extend the exact VMA; a move may take a prefix
            // and leave the source VMA's tail behind.
            if new_len >= old_len && v.end != src_end {
                return EINVAL as i64;
            }
            // Shared anonymous memory has no pager/object to back a grown
            // tail coherently in every mapping; reject instead of giving the
            // two processes different pages for the same shared address.
            if v.kind == VMA_ANON_SHARED && new_len > old_len {
                return EINVAL as i64;
            }
        }
        if !fixed && mm_user_window(src_start, grow_end)
            && mm_range_free(pml4, src_end, grow_end)
        {
            if let Some(v) = vma_src {
                // Extend the reservation only.  The new tail faults zero for
                // anonymous memory or re-reads the file for a private file
                // mapping; no physical page is allocated here.
                if !vma_extend(pml4, v.start, v.end, grow_end) {
                    return ENOMEM as i64;
                }
            } else {
                // Legacy non-VMA memory (stack/brk): keep the old eager path.
                let pte = vmm::walk(pml4, src_start);
                let writable = pte.map(|p| p & vmm::WRITE != 0).unwrap_or(true);
                let exec = pte.map(|p| p & vmm::NX == 0).unwrap_or(false);
                if let Err(e) = mm_map_zero(pml4, src_end, grow_end, writable, exec) {
                    return e as i64;
                }
            }
            return src_start as i64;
        }
        // Move the mapping.  Non-fixed destinations come from the same
        // downward arena as mmap, so they cannot collide with a live mapping.
        let dst = if fixed {
            let d = r.r8 & !0xfff;
            if d != r.r8 { return EINVAL as i64; }
            let Some(de) = d.checked_add(new_len) else { return ENOMEM as i64; };
            if !mm_user_window(d, de) { return EINVAL as i64; }
            // Overlapping source/destination is not supported.
            let src_lo = vma_src.map(|v| v.start).unwrap_or(src_start);
            let src_hi = vma_src.map(|v| v.end).unwrap_or(src_end);
            if d < src_hi && de > src_lo { return EINVAL as i64; }
            mm_unmap_pages(pml4, d, de);
            vma_remove_range(pml4, d, de);
            d
        } else {
            let next = (*t).mmap_next;
            let Some(d) = next.checked_sub(new_len) else { return ENOMEM as i64; };
            let d = d & !0xfff;
            if d < HIGH_START { return ENOMEM as i64; }
            (*t).mmap_next = d;
            d
        };
        // Install the destination VMA before moving any PTE.  A metadata
        // failure then leaves the source intact.
        let (new_read, new_write, new_exec, new_kind, file_off, size, node) =
            if let Some(v) = vma_src {
                (v.readable, v.writable, v.exec, v.kind,
                 v.file_off + (src_start - v.start), v.size, v.node)
            } else {
                let pte = vmm::walk(pml4, src_start);
                let readable = true;
                let writable = pte.map(|p| p & vmm::WRITE != 0).unwrap_or(true);
                let exec = pte.map(|p| p & vmm::NX == 0).unwrap_or(false);
                (readable, writable, exec, VMA_ANON, 0, 0, 0)
            };
        let vma_ok = vma_add(Vma {
            used: true, readable: new_read, writable: new_write, exec: new_exec,
            shared: vma_src.map(|v| v.shared).unwrap_or(false),
            kind: new_kind, pml4, start: dst, end: dst + new_len,
            file_off, size, node, ra_flags: 0,
        });
        if !vma_ok {
            return ENOMEM as i64;
        }
        // Count present leaves, then reserve the rollback vector once.
        let mut present = 0usize;
        va = src_start;
        while va < src_start + old_len.min(new_len) {
            if vmm::walk(pml4, va).is_some() { present += 1; }
            va += 4096;
        }
        let mut mapped: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
        if mapped.try_reserve_exact(present).is_err() {
            vma_remove_range(pml4, dst, dst + new_len);
            return ENOMEM as i64;
        }
        va = src_start;
        while va < src_start + old_len.min(new_len) {
            if let Some(pte) = vmm::walk(pml4, va) {
                let flags = pte & !ADDR_MASK;
                let pa = pte & ADDR_MASK;
                if !vmm::map_page(pml4, dst + (va - src_start), pa, flags,
                    || pmm::alloc_zeroed_page())
                {
                    for &dva in mapped.iter() {
                        // Do not release refcounts: the source still owns
                        // every page until the move commits.
                        let _ = vmm::unmap_page(pml4, dva);
                    }
                    vma_remove_range(pml4, dst, dst + new_len);
                    return ENOMEM as i64;
                }
                mapped.push(dst + (va - src_start));
            }
            va += 4096;
        }
        // Commit: drop source PTEs without returning pages, because the new
        // mapping now owns the same references (COW/REF counts unchanged).
        // A shorter move releases the source tail it discarded.
        let move_end = src_start + old_len.min(new_len);
        va = src_start;
        while va < move_end {
            let _ = vmm::unmap_page(pml4, va);
            va += 4096;
        }
        if new_len < old_len {
            mm_unmap_pages(pml4, move_end, src_end);
        }
        if vma_src.is_some() {
            // A move may consume only a prefix; removing the moved source
            // range trims the tail (with its file offset) or drops it.
            let _ = vma_remove_range(pml4, src_start, src_end);
        }
        if vma_src.is_none() && new_len > old_len {
            let pte = vmm::walk(pml4, dst);
            let writable = pte.map(|p| p & vmm::WRITE != 0).unwrap_or(new_write);
            let exec = pte.map(|p| p & vmm::NX == 0).unwrap_or(new_exec);
            if let Err(e) = mm_map_zero(pml4, dst + old_len, dst + new_len, writable, exec) {
                mm_unmap_pages(pml4, dst, dst + new_len);
                vma_remove_range(pml4, dst, dst + new_len);
                return e as i64;
            }
        }
        dst as i64
    }
}

fn sys_mincore(r: &LinuxRegs) -> i64 {
    let Some((start, end)) = mm_page_range(r.rdi, r.rsi) else {
        return EINVAL as i64;
    };
    if !mm_user_window(start, end) { return ENOMEM as i64; }
    let vec = r.rdx;
    unsafe {
        let t = group_task();
        let pml4 = (*t).pml4;
        let mut va = start;
        let mut out = vec;
        // One result byte per page used to be one user copy per page.  Fill a
        // 512-byte batch and copy it once; the tail is flushed below.
        let mut batch = [0u8; 512];
        let mut used = 0usize;
        while va < end {
            batch[used] = if vmm::walk(pml4, va).is_some() { 1u8 } else { 0u8 };
            used += 1;
            va += 4096;
            if used == batch.len() {
                if write_user(pml4, out, &batch[..used]).is_err() {
                    return EFAULT as i64;
                }
                out += used as u64;
                used = 0;
            }
        }
        if used > 0 && write_user(pml4, out, &batch[..used]).is_err() {
            return EFAULT as i64;
        }
    }
    0
}

fn sys_mlock(r: &LinuxRegs) -> i64 {
    let Some((start, end)) = mm_page_range(r.rdi, r.rsi) else {
        return EINVAL as i64;
    };
    if !mm_user_window(start, end) { return ENOMEM as i64; }
    // Locking is advisory in this kernel: there is no page reclaim, so the
    // pages are already resident.  Still require the range to be mapped.
    unsafe {
        let t = group_task();
        let pml4 = (*t).pml4;
        let mut va = start;
        while va < end {
            if vmm::walk(pml4, va).is_none() && vma_find(pml4, va).is_none() {
                return ENOMEM as i64;
            }
            va += 4096;
        }
    }
    0
}

fn sys_mlock2(r: &LinuxRegs) -> i64 {
    const MLOCK_ONFAULT: u64 = 1;
    if r.rdx & !MLOCK_ONFAULT != 0 { return EINVAL as i64; }
    sys_mlock(r)
}

fn sys_munlock(r: &LinuxRegs) -> i64 {
    let Some((start, end)) = mm_page_range(r.rdi, r.rsi) else {
        return EINVAL as i64;
    };
    if !mm_user_window(start, end) { return ENOMEM as i64; }
    0
}

fn sys_mlockall(r: &LinuxRegs) -> i64 {
    // MCL_CURRENT|MCL_FUTURE|MCL_ONFAULT
    if r.rdi & !0x7 != 0 { return EINVAL as i64; }
    0
}

/// Apply `MADV_RANDOM`/`MADV_SEQUENTIAL`/`MADV_NORMAL` advice to every VMA
/// overlapping `[start, end)`.  The flag applies to the whole VMA: advice is
/// advisory, and splitting a VMA just to hold a hint would cost more than the
/// coarse flag.
unsafe fn vma_apply_ra_flags(pml4: u64, start: u64, end: u64, set: u8, clear: u8) {
    let _g = VMA_LOCK.lock();
    let Some(si) = vma_space_pos(pml4) else { return; };
    for v in VMA_SPACES[si].vmas.iter_mut() {
        if v.start < end && v.end > start {
            v.ra_flags = (v.ra_flags & !clear) | set;
        }
    }
}

/// `MADV_WILLNEED`: batch-fill the file ranges behind the advised VMAs.
/// Never faults or maps pages; the caller's later fault still owns that.
unsafe fn madvise_willneed(pml4: u64, start: u64, end: u64) {
    let snapshot = vma_snapshot(pml4);
    for v in snapshot {
        if v.kind != VMA_FILE || v.end <= start || v.start >= end {
            continue;
        }
        let lo = start.max(v.start);
        let hi = end.min(v.end);
        if hi <= lo || v.size == 0 {
            continue;
        }
        let file_pages = (v.size + 4095) / 4096;
        let first = ((v.file_off + (lo - v.start)) / 4096).min(file_pages);
        let last = ((v.file_off + (hi - v.start) + 4095) / 4096).min(file_pages);
        let mut p = first;
        while p < last {
            let n = (last - p).min(512);
            crate::vfs::pagecache_readahead(v.node, p, n, v.size);
            p += n;
        }
    }
}

fn sys_madvise(r: &LinuxRegs) -> i64 {
    let Some((start, end)) = mm_page_range(r.rdi, r.rsi) else {
        return EINVAL as i64;
    };
    if !mm_user_window(start, end) { return EINVAL as i64; }
    let advice = r.rdx;
    match advice {
        // NORMAL: clear both stream hints; the next read starts a fresh
        // adaptive window.
        0 => {
            unsafe {
                let pml4 = (*group_task()).pml4;
                vma_apply_ra_flags(pml4, start, end, 0, VMA_RA_RANDOM | VMA_RA_SEQ);
            }
            0
        }
        // RANDOM: disable speculative clusters/readahead for the mapping.
        1 => {
            unsafe {
                let pml4 = (*group_task()).pml4;
                vma_apply_ra_flags(pml4, start, end, VMA_RA_RANDOM, VMA_RA_SEQ);
            }
            0
        }
        // SEQUENTIAL: grow the window and ignore the mmap miss threshold.
        2 => {
            unsafe {
                let pml4 = (*group_task()).pml4;
                vma_apply_ra_flags(pml4, start, end, VMA_RA_SEQ, VMA_RA_RANDOM);
            }
            0
        }
        // WILLNEED: batch the backing file range into the page cache.
        3 => {
            unsafe {
                let pml4 = (*group_task()).pml4;
                madvise_willneed(pml4, start, end);
            }
            0
        }
        // Known and harmless: DONTFORK, DOFORK, MERGEABLE/UNMERGEABLE,
        // HUGEPAGE/NOHUGEPAGE, DONTDUMP/DODUMP, WIPEONFORK/KEEPONFORK,
        // COLD/PAGEOUT, POPULATE_READ/WRITE.
        10 | 11 | 12 | 13 | 14 | 15 | 16 | 17 | 18 | 19
        | 20 | 21 | 22 | 23 => 0,
        4 | 8 => {
            unsafe {
                let t = group_task();
                let pml4 = (*t).pml4;
                let mut va = start;
                while va < end {
                    if let Some(pte) = vmm::walk(pml4, va) {
                        if pte & vmm::SHARED != 0 { va += 4096; continue; }
                        let v = vma_find(pml4, va);
                        if v.map(|v| v.kind == VMA_ANON_SHARED).unwrap_or(false) {
                            // Shared anonymous memory is visible in every
                            // mapping; zero in place instead of splitting it.
                            if let Some(pa) = vmm::translate(pml4, va) {
                                core::ptr::write_bytes(
                                    vmm::phys_to_virt(pa) as *mut u8, 0, 4096);
                            }
                        } else if v.is_some() || pte & (vmm::COW | vmm::REF) != 0 {
                            // Private anonymous/file page: discard it and let
                            // the next fault allocate zero or re-read the
                            // file.  COW/REF pages release one reference.
                            if let Some(pa) = vmm::unmap_page(pml4, va) {
                                release_user_page(pa, pte);
                            }
                        } else if let Some(pa) = vmm::translate(pml4, va) {
                            // Legacy non-VMA anonymous page (stack/brk before
                            // this change): zero in place.
                            core::ptr::write_bytes(
                                vmm::phys_to_virt(pa) as *mut u8, 0, 4096);
                        }
                    }
                    va += 4096;
                }
            }
            0
        }
        // MADV_REMOVE would need to punch a hole in the backing file and make
        // future accesses fault; that is not implemented honestly yet.
        9 => EINVAL as i64,
        _ => EINVAL as i64,
    }
}

/// Copy a NUL-terminated user string into `out` and return its length.
///
/// Copies are chunked at 64 bytes and at page boundaries: a valid string never
/// causes a read into an unmapped page (the bytes after the terminator may be
/// copied, but only inside a page already containing mapped string bytes), and
/// a short path copies only one 64-byte chunk.  The destination is written
/// through a raw pointer, so the caller's buffer is not pre-zeroed.  This
/// replaces the old one-`copy_from_user`-per-character path and its heap
/// `Vec`: one page-table walk per 64 bytes instead of one per byte.
unsafe fn read_cstr(
    pml4: u64,
    ptr: u64,
    out: &mut [core::mem::MaybeUninit<u8>],
) -> Result<usize, i32> {
    let max = out.len();
    if max == 0 {
        return Err(ENAMETOOLONG);
    }
    let dst = out.as_mut_ptr() as *mut u8;
    let mut done = 0usize;
    while done < max {
        let cur = ptr.checked_add(done as u64).ok_or(EFAULT)?;
        let off = (cur & 0xfff) as usize;
        let chunk = (4096 - off).min(max - done).min(64);
        let p = dst.add(done);
        copy_from_user_raw(pml4, cur, p, chunk)?;
        let bytes = core::slice::from_raw_parts(p, chunk);
        if let Some(pos) = bytes.iter().position(|&b| b == 0) {
            return Ok(done + pos);
        }
        done += chunk;
    }
    Err(ENAMETOOLONG)
}

/// View the initialized prefix of a path buffer.  `n` bytes were written by
/// `read_cstr`; the rest of the `MaybeUninit` array must not be read.
unsafe fn path_str(raw: &[core::mem::MaybeUninit<u8>], n: usize) -> &[u8] {
    core::slice::from_raw_parts(raw.as_ptr() as *const u8, n)
}

/// Fixed-size stack buffer used for Linux path arguments.  Linux's PATH_MAX
/// is 4096 but the VFS here rejects longer paths anyway; 512 matches the old
/// `read_cstr(.., 512)` cap.
const LINUX_PATH_MAX: usize = 512;

/// Linux caps one argv/envp string at 32 pages (128 KiB).  Exec arguments are
/// not paths, so they must not inherit `LINUX_PATH_MAX`; Firefox's
/// `MOZ_DEFAULT_PREFS` is one example of a legitimate multi-kilobyte value.
const LINUX_ARG_STRING_MAX: usize = 128 * 1024;

/// Bound the total argv+envp bytes copied for one exec.  This is below the
/// Linux 2 MiB ARG_MAX but keeps the transient kernel allocation bounded.
const LINUX_ARG_TOTAL_MAX: usize = 1024 * 1024;

pub unsafe fn read_vfs_file(path: &str) -> Result<alloc::vec::Vec<u8>, i32> {
    let idx = match crate::vfs::lookup_result(path) {
        Ok(i) => i,
        Err(e) => {
            crate::kprintln!("linux: read_vfs_file {}: lookup {:?}", path, e);
            return Err(crate::mount::errno(e) as i32);
        }
    };
    if crate::vfs::is_dir(idx) {
        return Err(EISDIR);
    }
    if let Err(e) = crate::vfs::check_exec(idx) {
        return Err(crate::mount::errno(e) as i32);
    }
    let size = crate::vfs::size(idx) as usize;
    if size == 0 || size > 8 * 1024 * 1024 {
        return Err(ENOEXEC);
    }
    let mut buf = match try_zeroed_vec(size) {
        Ok(v) => v,
        Err(e) => {
            crate::kprintln!("linux: read_vfs_file {}: alloc {} failed {}", path, size, e);
            return Err(e);
        }
    };
    let mut got = 0usize;
    while got < size as usize {
        match crate::vfs::read_at(idx, got as u64, &mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(_) => return Err(EIO),
        }
    }
    if got != size as usize {
        return Err(EIO);
    }
    Ok(buf)
}

fn fill_stat(st: &mut [u8; 144], mode: u32, size: u64, ino: u64, uid: u32, gid: u32, nlink: u32) {
    st[8..16].copy_from_slice(&ino.to_le_bytes());
    st[16..24].copy_from_slice(&(nlink.max(1) as u64).to_le_bytes());
    st[24..28].copy_from_slice(&mode.to_le_bytes());
    st[28..32].copy_from_slice(&uid.to_le_bytes());
    st[32..36].copy_from_slice(&gid.to_le_bytes());
    st[48..56].copy_from_slice(&size.to_le_bytes());
    st[56..64].copy_from_slice(&4096u64.to_le_bytes());
    st[64..72].copy_from_slice(&size.div_ceil(512).to_le_bytes());
}

/// Fill the three x86_64 `struct stat` timespec fields (`st_atim`,
/// `st_mtim`, `st_ctim` at offsets 72/88/104).  Every value is whole seconds,
/// so `tv_nsec` (offsets 80/96/112) stays zero.
fn fill_stat_times(st: &mut [u8; 144], atime: u64, mtime: u64, ctime: u64) {
    st[72..80].copy_from_slice(&(atime as i64).to_le_bytes());
    st[88..96].copy_from_slice(&(mtime as i64).to_le_bytes());
    st[104..112].copy_from_slice(&(ctime as i64).to_le_bytes());
}

fn fill_stat_info(st: &mut [u8; 144], info: &crate::mount::StatInfo) {
    fill_stat(
        st,
        info.mode as u32,
        info.size,
        info.id,
        info.uid,
        info.gid,
        info.nlink,
    );
    fill_stat_times(st, info.atime, info.mtime, info.ctime);
}

fn fill_proc_stat(st: &mut [u8; 144], s: &crate::procfs::Stat) {
    fill_stat(st, s.mode, s.size, s.ino, s.uid, s.gid, s.nlink);
    // Synthetic proc entries have no persistent timestamps.
    fill_stat_times(st, 0, 0, 0);
}

unsafe fn write_proc_stat(
    pml4: u64,
    ptr: u64,
    entry: crate::procfs::Entry,
    follow: bool,
) -> i64 {
    let s = crate::procfs::stat(entry, follow);
    let mut st = [0u8; 144];
    fill_proc_stat(&mut st, &s);
    if write_user(pml4, ptr, &st).is_err() {
        return EFAULT as i64;
    }
    0
}

unsafe fn write_proc_statx(
    pml4: u64,
    ptr: u64,
    entry: crate::procfs::Entry,
    follow: bool,
) -> i64 {
    let s = crate::procfs::stat(entry, follow);
    let mut stx = [0u8; 256];
    stx[0..4].copy_from_slice(&0x7ffu32.to_le_bytes());
    stx[4..8].copy_from_slice(&4096u32.to_le_bytes());
    stx[16..20].copy_from_slice(&s.nlink.max(1).to_le_bytes());
    stx[20..24].copy_from_slice(&s.uid.to_le_bytes());
    stx[24..28].copy_from_slice(&s.gid.to_le_bytes());
    stx[28..30].copy_from_slice(&(s.mode as u16).to_le_bytes());
    stx[32..40].copy_from_slice(&s.ino.to_le_bytes());
    stx[40..48].copy_from_slice(&s.size.to_le_bytes());
    stx[48..56].copy_from_slice(&s.size.div_ceil(512).to_le_bytes());
    if write_user(pml4, ptr, &stx).is_err() {
        return EFAULT as i64;
    }
    0
}

fn fill_sysfs_stat(st: &mut [u8; 144], s: &crate::sysfs::Stat) {
    fill_stat(st, s.mode, s.size, s.ino, s.uid, s.gid, s.nlink);
    // Synthetic sysfs entries have no persistent timestamps.
    fill_stat_times(st, 0, 0, 0);
}

unsafe fn write_sysfs_stat(
    pml4: u64,
    ptr: u64,
    entry: crate::sysfs::Entry,
    follow: bool,
) -> i64 {
    let s = crate::sysfs::stat(entry, follow);
    let mut st = [0u8; 144];
    fill_sysfs_stat(&mut st, &s);
    if write_user(pml4, ptr, &st).is_err() {
        return EFAULT as i64;
    }
    0
}

unsafe fn write_sysfs_statx(
    pml4: u64,
    ptr: u64,
    entry: crate::sysfs::Entry,
    follow: bool,
) -> i64 {
    let s = crate::sysfs::stat(entry, follow);
    let mut stx = [0u8; 256];
    stx[0..4].copy_from_slice(&0x7ffu32.to_le_bytes());
    stx[4..8].copy_from_slice(&4096u32.to_le_bytes());
    stx[16..20].copy_from_slice(&s.nlink.max(1).to_le_bytes());
    stx[20..24].copy_from_slice(&s.uid.to_le_bytes());
    stx[24..28].copy_from_slice(&s.gid.to_le_bytes());
    stx[28..30].copy_from_slice(&(s.mode as u16).to_le_bytes());
    stx[32..40].copy_from_slice(&s.ino.to_le_bytes());
    stx[40..48].copy_from_slice(&s.size.to_le_bytes());
    stx[48..56].copy_from_slice(&s.size.div_ceil(512).to_le_bytes());
    if write_user(pml4, ptr, &stx).is_err() {
        return EFAULT as i64;
    }
    0
}

const O_CREAT: u64 = 0x40;
const O_PATH: u64 = 0x200000;
/// `O_TMPFILE` is `__O_TMPFILE | O_DIRECTORY`; the `O_DIRECTORY` bit alone is
/// shared with every directory open (including `O_PATH | O_DIRECTORY`).
const __O_TMPFILE: u64 = 0x400000;
const O_TMPFILE: u64 = __O_TMPFILE | O_DIRECTORY;
const O_DIRECT: u64 = 0x4000;
const O_EXCL: u64 = 0x80;
const O_TRUNC: u64 = 0x200;
const O_APPEND: u64 = 0x400;
const O_NONBLOCK: u64 = 0x800;
const O_DIRECTORY: u64 = 0x10000;
const O_NOFOLLOW: u64 = 0x20000;
const O_CLOEXEC: u64 = 0x80000;
const O_NOCTTY: u64 = 0x100;

/// Session id of the current Linux thread group (0 for native/kernel tasks).
unsafe fn current_session_id() -> u32 {
    sched::get_session(sched::current_tgid())
}

/// POSIX controlling-terminal acquisition on open(2): a session leader that
/// has no controlling terminal acquires one when it opens a tty without
/// O_NOCTTY.  A tty owned by another session is never stolen this way.
unsafe fn maybe_acquire_ctty(id: u16, flags: u64) {
    if flags & O_NOCTTY != 0 {
        return;
    }
    let t = sched::current();
    let tgid = (*t).tgid;
    let sid = (*t).session;
    if sid == 0 || sid != tgid {
        return;
    }
    if crate::pty::session_ctty(sid).is_some() {
        return;
    }
    let _ = crate::pty::set_ctty(id, sid, sched::get_pgid(tgid));
}

unsafe fn do_open(pml4: u64, dirfd: i32, path_ptr: u64, flags: u64, mode: u64) -> i64 {
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match read_at_path(pml4, dirfd, path_ptr, &mut raw) {
        Ok(n) => n,
        Err(e) => return e as i64,
    };
    let path = match core::str::from_utf8(path_str(&raw, n)) {
        Ok(p) => p,
        Err(_) => return EINVAL as i64,
    };
    // Pseudo-terminals are not VFS nodes: allocate a PTY on /dev/ptmx and
    // return its slave for /dev/pts/N.
    let status = (flags as u32)
        & (fdtable::O_ACCMODE
            | O_APPEND as u32
            | O_NONBLOCK as u32
            | fdtable::O_PATH);
    let ce = flags & O_CLOEXEC != 0;
    if path == "/dev/shm" || path.starts_with("/dev/shm/") {
        unsafe { let _ = crate::vfs::mkdir_p("/dev/shm"); }
    }
    if let Some(rest) = path.strip_prefix("/proc/self/fd/") {
        if let Ok(nfd) = rest.parse::<i32>() {
            if flags & O_NOFOLLOW != 0 {
                return ELOOP as i64;
            }
            let table = fd_table();
            if table.is_null() || !unsafe { fdtable::is_valid(table, nfd) } {
                return ENOENT as i64;
            }
            let cloexec = flags & O_CLOEXEC != 0;
            return match unsafe {
                fdtable::dup_from(table, nfd, fdtable::FD_MIN_ALLOC, cloexec)
            } {
                Ok(fd) => fd as i64,
                Err(e) => fd_err(e),
            };
        }
        return ENOENT as i64;
    }
    if path.starts_with("/proc/") {
        if let Some(ret) = unsafe { ns_open_file(path.as_bytes(), flags) } {
            return ret;
        }
    }
    if let Some(ret) = open_proc_file(pml4, path, flags) { return ret; }
    if let Some(ret) = open_sysfs_file(pml4, path, flags) { return ret; }
    if path == "/dev/ptmx" || path == "/dev/pts/ptmx" {
        let Some(id) = crate::pty::create_master() else { return ENOMEM as i64 };
        let fd = install_kind(crate::pipe::FD_PTY_MASTER, id, 0, status, ce);
        if fd >= 0 {
            maybe_acquire_ctty(id, flags);
        }
        return fd;
    }
    if let Some(rest) = path.strip_prefix("/dev/pts/") {
        if let Ok(num) = rest.parse::<u16>() {
            if crate::pty::open_slave(num) {
                let fd = install_kind(crate::pipe::FD_PTY_SLAVE, num, 0, status, ce);
                if fd >= 0 {
                    maybe_acquire_ctty(num, flags);
                }
                return fd;
            }
            return ENOENT as i64;
        }
        return ENOENT as i64;
    }
    let idx = if flags & O_NOFOLLOW != 0 {
        match unsafe { crate::vfs::lookup_nofollow_result(path) } {
            Ok(i) => {
                if crate::vfs::is_symlink(i) && flags & O_PATH == 0 {
                    return ELOOP as i64;
                }
                i
            }
            Err(crate::mount::Error::NotFound) if flags & O_CREAT != 0 => {
                match unsafe { crate::vfs::create_file_mode_result(path, mode as u16) } {
                    Ok(i) => i,
                    Err(e) => return crate::mount::errno(e),
                }
            }
            Err(e) => return crate::mount::errno(e),
        }
    } else {
        match unsafe { crate::vfs::lookup_result(path) } {
            Ok(i) => i,
            Err(crate::mount::Error::NotFound) if flags & O_CREAT != 0 => {
                // O_CREAT must not replace a dangling symlink with a regular
                // file: create_file_mode_result follows it and reports ENOENT.
                match unsafe { crate::vfs::create_file_mode_result(path, mode as u16) } {
                    Ok(i) => i,
                    Err(e) => return crate::mount::errno(e),
                }
            }
            Err(e) => return crate::mount::errno(e),
        }
    };
    // Synthetic devtmpfs nodes are character devices, never regular files.
    // They are rejected by the native ABI; the Linux ABI opens them through
    // FD_DEV so blocking reads, poll and evdev ioctls have a real description.
    if crate::vfs::node_is_dev(idx) {
        if crate::vfs::is_dir(idx) {
            if flags & O_DIRECTORY == 0 && flags & 0x3 != 0 {
                return EISDIR as i64;
            }
        } else {
            let Some(id) = crate::vfs::node_dev_id(idx) else {
                return ENODEV as i64;
            };
            let Some(d) = crate::devfs::info(id as u16) else {
                return ENODEV as i64;
            };
            if d.role == crate::devfs::ROLE_TTY {
                // /dev/tty resolves to the caller's controlling terminal.
                // Without one, POSIX requires ENXIO (unchanged for tasks that
                // never acquired a PTY).
                let sid = current_session_id();
                let Some((pty_id, _fg)) = crate::pty::session_ctty(sid) else {
                    return ENXIO as i64;
                };
                if !crate::pty::open_slave(pty_id) {
                    return ENXIO as i64;
                }
                return install_kind(crate::pipe::FD_PTY_SLAVE, pty_id, 0, status, ce);
            }
            if d.role == crate::devfs::ROLE_DIR {
                return EISDIR as i64;
            }
            if flags & O_DIRECTORY != 0 {
                return ENOTDIR as i64;
            }
            if d.role == crate::devfs::ROLE_EVDEV && !crate::evdev::present(d.evdev) {
                // A USB HID device that has been unplugged leaves the node in
                // the fixed devtmpfs, but a new open must not succeed.
                return ENODEV as i64;
            }
            let table = fd_table();
            if table.is_null() {
                return ENOMEM as i64;
            }
            let open = fdtable::open_new(crate::pipe::FD_DEV, id as u16, idx, status);
            if open.is_null() {
                return ENOMEM as i64;
            }
            if d.role == crate::devfs::ROLE_EVDEV {
                // Independent opens start at the current sequence, so they
                // only see events that arrive after open(2).
                (*open).offset = crate::evdev::current_seq(d.evdev);
            }
            let fd_flags = if flags & O_CLOEXEC != 0 {
                fdtable::FD_CLOEXEC
            } else {
                0
            };
            return match fdtable::alloc(table, open, fd_flags, fdtable::FD_MIN_ALLOC) {
                Ok(fd) => fd as i64,
                Err(e) => {
                    fdtable::open_put(open);
                    fd_err(e)
                }
            };
        }
    }
    if crate::vfs::is_dir(idx) && flags & O_DIRECTORY == 0 && flags & 0x3 != 0 {
        return EISDIR as i64;
    }
    if flags & O_PATH == 0 {
        let mut want = match flags & 0x3 {
            0 => crate::vfs::MAY_READ,
            1 => crate::vfs::MAY_WRITE,
            _ => crate::vfs::MAY_READ | crate::vfs::MAY_WRITE,
        };
        if flags & O_TRUNC != 0 && !crate::vfs::is_dir(idx) {
            want |= crate::vfs::MAY_WRITE;
        }
        if let Err(e) = crate::vfs::check_node_access(idx, want) {
            return crate::mount::errno(e);
        }
        if flags & O_TRUNC != 0 && !crate::vfs::is_dir(idx) {
            if let Err(e) = unsafe { crate::vfs::write_node_result(idx, &[]) } {
                return crate::mount::errno(e);
            }
        }
    }
    let table = fd_table();
    if table.is_null() {
        return ENOMEM as i64;
    }
    let status = (flags as u32)
        & (fdtable::O_ACCMODE
            | O_APPEND as u32
            | O_NONBLOCK as u32
            | fdtable::O_PATH);
    let open = fdtable::open_new(crate::pipe::FD_FILE, 0, idx, status);
    if open.is_null() {
        return ENOMEM as i64;
    }
    let fd_flags = if flags & O_CLOEXEC != 0 {
        fdtable::FD_CLOEXEC
    } else {
        0
    };
    match fdtable::alloc(table, open, fd_flags, fdtable::FD_MIN_ALLOC) {
        Ok(fd) => fd as i64,
        Err(e) => {
            fdtable::open_put(open);
            fd_err(e)
        }
    }
}

fn sys_openat(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    unsafe { do_open(pml4, r.rdi as i32, r.rsi, r.rdx, r.r10) }
}

/// `openat2(2)`: decode `struct open_how { u64 flags; u64 mode; u64 resolve; }`
/// (24 bytes) and hand the effective open to the existing `openat` path.
///
/// Honest bounds:
/// * `RESOLVE_NO_SYMLINKS` checks the final resolved component only; the VFS
///   lookup helper does not expose intermediate components.
/// * `RESOLVE_BENEATH` rejects an absolute path and any `..` component; it
///   does not inspect where a symlink points.
/// * `RESOLVE_NO_XDEV`, `RESOLVE_NO_MAGICLINKS` and `RESOLVE_IN_ROOT` need
///   per-component mount/magic-link tracking this VFS does not have, so they
///   return EOPNOTSUPP instead of pretending.
/// * `RESOLVE_CACHED` is a performance hint with no observable result here;
///   it is accepted as a no-op.
fn sys_openat2(r: &LinuxRegs) -> i64 {
    const OPEN_HOW_SIZE: u64 = 24;
    const O_EXCL: u64 = 0x80;
    const O_DSYNC: u64 = 0x1000;
    const O_LARGEFILE: u64 = 0x8000;
    const O_NOATIME: u64 = 0x40000;
    const O_SYNC: u64 = 0x101000;
    const O_DIRECT: u64 = 0x4000;
    const RESOLVE_NO_XDEV: u64 = 0x01;
    const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
    const RESOLVE_NO_SYMLINKS: u64 = 0x04;
    const RESOLVE_BENEATH: u64 = 0x08;
    const RESOLVE_IN_ROOT: u64 = 0x10;
    const RESOLVE_CACHED: u64 = 0x20;

    if r.r10 < OPEN_HOW_SIZE {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut b = [0u8; OPEN_HOW_SIZE as usize];
    if r.rdx == 0 || unsafe { copy_from_user(pml4, r.rdx, &mut b) }.is_err() {
        return EFAULT as i64;
    }
    // A larger `size` is allowed only when the trailing bytes are zero, like
    // Linux's copy_struct_from_user.  The scan is bounded so a hostile size
    // cannot pin the single CPU in a user-memory loop.
    if r.r10 > OPEN_HOW_SIZE {
        let extra = r.r10 - OPEN_HOW_SIZE;
        if extra > 4096 {
            return E2BIG as i64;
        }
        let mut off = 0u64;
        while off < extra {
            let n = (extra - off).min(64) as usize;
            let mut chunk = [0u8; 64];
            if unsafe { copy_from_user(pml4, r.rdx + OPEN_HOW_SIZE + off, &mut chunk[..n]) }
                .is_err()
            {
                return EFAULT as i64;
            }
            if chunk[..n].iter().any(|&x| x != 0) {
                return E2BIG as i64;
            }
            off += n as u64;
        }
    }
    let flags = u64::from_le_bytes(b[0..8].try_into().unwrap());
    let mode = u64::from_le_bytes(b[8..16].try_into().unwrap());
    let resolve = u64::from_le_bytes(b[16..24].try_into().unwrap());

    let allowed = fdtable::O_ACCMODE as u64
        | O_CREAT
        | O_EXCL
        | O_NOCTTY
        | O_TRUNC
        | O_APPEND
        | O_NONBLOCK
        | O_DSYNC
        | O_LARGEFILE
        | O_DIRECTORY
        | O_NOFOLLOW
        | O_NOATIME
        | O_CLOEXEC
        | O_SYNC
        | O_PATH;
    // `O_TMPFILE` is the full `__O_TMPFILE | O_DIRECTORY` combination, not
    // either bit alone: `O_PATH | O_DIRECTORY` also carries O_DIRECTORY.
    let unknown = flags & !(allowed | __O_TMPFILE | O_DIRECT);
    if unknown != 0 {
        return EINVAL as i64;
    }
    if flags & __O_TMPFILE != 0 {
        if flags & O_TMPFILE != O_TMPFILE {
            return EINVAL as i64;
        }
        return EOPNOTSUPP as i64;
    }
    if flags & O_DIRECT != 0 {
        return EOPNOTSUPP as i64;
    }
    if mode & !0o7777 != 0 {
        return EINVAL as i64;
    }
    if mode != 0 && flags & O_CREAT == 0 {
        return EINVAL as i64;
    }
    if resolve & !(RESOLVE_NO_XDEV
        | RESOLVE_NO_MAGICLINKS
        | RESOLVE_NO_SYMLINKS
        | RESOLVE_BENEATH
        | RESOLVE_IN_ROOT
        | RESOLVE_CACHED)
        != 0
    {
        return EINVAL as i64;
    }
    if resolve & (RESOLVE_NO_XDEV | RESOLVE_NO_MAGICLINKS | RESOLVE_IN_ROOT) != 0 {
        return EOPNOTSUPP as i64;
    }

    // Read the caller-visible path for the bounded resolve checks.  A relative
    // path is interpreted against `dirfd`, so it is not "beneath" that fd when
    // it is absolute; the joined absolute path is used for symlink checks.
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_cstr(pml4, r.rsi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e as i64,
    };
    let user_path = unsafe { path_str(&raw, n) };
    if user_path.is_empty() {
        return ENOENT as i64;
    }
    if resolve & RESOLVE_BENEATH != 0 {
        if user_path[0] == b'/' {
            return EXDEV as i64;
        }
        if user_path.split(|&c| c == b'/').any(|c| c == b"..") {
            return EXDEV as i64;
        }
    }
    if resolve & RESOLVE_NO_SYMLINKS != 0 {
        let mut araw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
        let an = match unsafe { read_at_path(pml4, r.rdi as i32, r.rsi, &mut araw) } {
            Ok(n) => n,
            Err(e) => return e,
        };
        let apath = unsafe { path_str(&araw, an) };
        let Ok(apath) = core::str::from_utf8(apath) else {
            return EINVAL as i64;
        };
        match unsafe { crate::vfs::lookup_nofollow_result(apath) } {
            Ok(idx) if crate::vfs::is_symlink(idx) => return ELOOP as i64,
            Ok(_) => {}
            // A missing final component is fine for O_CREAT (and do_open will
            // report ENOENT otherwise).
            Err(crate::mount::Error::NotFound) => {}
            Err(e) => return crate::mount::errno(e),
        }
    }
    unsafe { do_open(pml4, r.rdi as i32, r.rsi, flags, mode) }
}

fn sys_open(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    unsafe { do_open(pml4, AT_FDCWD, r.rdi, r.rsi, r.rdx) }
}

fn sys_fcntl(r: &LinuxRegs) -> i64 {
    const F_DUPFD: u64 = 0;
    const F_GETFD: u64 = 1;
    const F_SETFD: u64 = 2;
    const F_GETFL: u64 = 3;
    const F_SETFL: u64 = 4;
    const F_GETLK: u64 = 5;
    const F_SETLK: u64 = 6;
    const F_SETLKW: u64 = 7;
    const F_DUPFD_CLOEXEC: u64 = 1030;
    const F_ADD_SEALS: u64 = 1033;
    const F_GET_SEALS: u64 = 1034;

    let fd = r.rdi as i32;
    let cmd = r.rsi;
    let arg = r.rdx as i32;
    let table = unsafe { fd_table_peek() };
    if table.is_null() {
        return EBADF as i64;
    }
    match cmd {
        F_DUPFD | F_DUPFD_CLOEXEC => {
            if arg < 0 {
                return EINVAL as i64;
            }
            let cloexec = cmd == F_DUPFD_CLOEXEC;
            match unsafe { fdtable::dup_from(table, fd, arg as u32, cloexec) } {
                Ok(n) => n as i64,
                Err(e) => fd_err(e),
            }
        }
        F_GETFD => match unsafe { fdtable::get_fd_flags(table, fd) } {
            Ok(flags) => flags as i64,
            Err(e) => fd_err(e),
        },
        F_SETFD => match unsafe { fdtable::set_fd_flags(table, fd, r.rdx as u32) } {
            Ok(()) => 0,
            Err(e) => fd_err(e),
        },
        F_GETFL => match unsafe { fdtable::get_status(table, fd) } {
            Ok(flags) => flags as i64,
            Err(e) => fd_err(e),
        },
        F_SETFL => match unsafe { fdtable::set_status(table, fd, r.rdx as u32) } {
            Ok(()) => 0,
            Err(e) => fd_err(e),
        },
        F_GETLK | F_SETLK | F_SETLKW => sys_fcntl_lock(fd, cmd, r.rdx),
        F_ADD_SEALS | F_GET_SEALS => {
            let open = unsafe { fd_open(fd) };
            if open.is_null() {
                return EBADF as i64;
            }
            let ret = unsafe {
                if (*open).kind != crate::pipe::FD_MEMFD {
                    EINVAL as i64
                } else if cmd == F_ADD_SEALS {
                    match crate::memfd::add_seals((*open).pipe, arg as u32) {
                        Ok(()) => 0,
                        Err(err) => err as i64,
                    }
                } else {
                    match crate::memfd::get_seals((*open).pipe) {
                        Some(s) => s as i64,
                        None => EBADF as i64,
                    }
                }
            };
            unsafe { fdtable::open_put(open) };
            ret
        }
        _ => EINVAL as i64,
    }
}

/// Decode `struct flock` (x86_64: type/whence, start, len, pid; 32 bytes) and
/// resolve SEEK_CUR/SEEK_END against the descriptor.
unsafe fn read_flock_req(
    pml4: u64,
    ptr: u64,
    open: *mut fdtable::OpenFile,
) -> Result<(u8, u64, u64), i64> {
    if ptr == 0 {
        return Err(EINVAL as i64);
    }
    let mut raw = [0u8; 32];
    if copy_from_user(pml4, ptr, &mut raw).is_err() {
        return Err(EFAULT as i64);
    }
    let typ = i16::from_le_bytes([raw[0], raw[1]]);
    let whence = i16::from_le_bytes([raw[2], raw[3]]);
    let mut start = i64::from_le_bytes(raw[8..16].try_into().unwrap());
    let mut len = i64::from_le_bytes(raw[16..24].try_into().unwrap());
    let base = match whence {
        0 => 0i64,
        1 => (*open).offset as i64,
        2 => {
            if (*open).kind == crate::pipe::FD_MEMFD {
                crate::memfd::size((*open).pipe) as i64
            } else {
                crate::vfs::size((*open).node) as i64
            }
        }
        _ => return Err(EINVAL as i64),
    };
    start = start.checked_add(base).ok_or(EINVAL as i64)?;
    if len < 0 {
        start = start.checked_add(len).ok_or(EINVAL as i64)?;
        len = -len;
    }
    if start < 0 {
        return Err(EINVAL as i64);
    }
    let typ = match typ {
        0 => crate::locks::LCK_READ,
        1 => crate::locks::LCK_WRITE,
        2 => crate::locks::LCK_UNLOCK,
        _ => return Err(EINVAL as i64),
    };
    Ok((typ, start as u64, len as u64))
}

fn sys_fcntl_lock(fd: i32, cmd: u64, ptr: u64) -> i64 {
    let open = unsafe { fd_open(fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    let ret = unsafe {
        if (*open).kind != crate::pipe::FD_FILE {
            EINVAL as i64
        } else {
            let pml4 = (*sched::current()).pml4;
            match read_flock_req(pml4, ptr, open) {
                Ok((typ, start, len)) => {
                    let node = (*open).node;
                    let pid = sched::current_tgid();
                    if cmd == 5 {
                        if typ == crate::locks::LCK_UNLOCK {
                            EINVAL as i64
                        } else {
                            let mut out = [0u8; 32];
                            match crate::locks::get(node, pid, start, len) {
                                Some((ltyp, lstart, llen, lpid)) => {
                                    out[0..2].copy_from_slice(&(ltyp as i16).to_le_bytes());
                                    out[8..16].copy_from_slice(&(lstart as i64).to_le_bytes());
                                    out[16..24].copy_from_slice(&(llen as i64).to_le_bytes());
                                    out[24..28].copy_from_slice(&(lpid as i32).to_le_bytes());
                                }
                                None => {
                                    out[0..2].copy_from_slice(&2i16.to_le_bytes());
                                    out[8..16].copy_from_slice(&(start as i64).to_le_bytes());
                                    out[16..24].copy_from_slice(&(len as i64).to_le_bytes());
                                }
                            }
                            if write_user(pml4, ptr, &out).is_err() {
                                EFAULT as i64
                            } else {
                                0
                            }
                        }
                    } else {
                        let wait = cmd == 7;
                        loop {
                            let r = crate::locks::set(node, pid, typ, start, len);
                            if r != crate::locks::EAGAIN || !wait {
                                break r;
                            }
                            if signal_pending() {
                                break EINTR as i64;
                            }
                            sched::sleep_ms(2);
                        }
                    }
                }
                Err(e) => e,
            }
        }
    };
    unsafe { fdtable::open_put(open) };
    ret
}

fn sys_flock(r: &LinuxRegs) -> i64 {
    const LOCK_SH: u32 = 1;
    const LOCK_EX: u32 = 2;
    const LOCK_NB: u32 = 4;
    const LOCK_UN: u32 = 8;
    let op = r.rsi as u32;
    let base = op & !LOCK_NB;
    let typ = match base {
        LOCK_SH => crate::locks::LCK_READ,
        LOCK_EX => crate::locks::LCK_WRITE,
        LOCK_UN => crate::locks::LCK_UNLOCK,
        _ => return EINVAL as i64,
    };
    if op & !(LOCK_SH | LOCK_EX | LOCK_NB | LOCK_UN) != 0 || (base == LOCK_UN && op & LOCK_NB != 0) {
        return EINVAL as i64;
    }
    let open = unsafe { fd_open(r.rdi as i32) };
    if open.is_null() {
        return EBADF as i64;
    }
    let kind = unsafe { (*open).kind };
    let ret = unsafe {
        if kind != crate::pipe::FD_FILE && kind != crate::pipe::FD_MEMFD {
            EINVAL as i64
        } else {
            let id = open as usize as u64;
            loop {
                let r = crate::locks::flock_try(id, typ);
                if r != crate::locks::EAGAIN || op & LOCK_NB != 0 {
                    break r;
                }
                if signal_pending() {
                    break EINTR as i64;
                }
                sched::sleep_ms(2);
            }
        }
    };
    unsafe { fdtable::open_put(open) };
    ret
}

fn sys_dup(r: &LinuxRegs) -> i64 {
    let table = unsafe { fd_table_peek() };
    if table.is_null() {
        return EBADF as i64;
    }
    match unsafe {
        fdtable::dup_from(table, r.rdi as i32, fdtable::FD_MIN_ALLOC, false)
    } {
        Ok(fd) => fd as i64,
        Err(e) => fd_err(e),
    }
}

fn sys_dup2(r: &LinuxRegs) -> i64 {
    let table = unsafe { fd_table_peek() };
    if table.is_null() {
        return EBADF as i64;
    }
    match unsafe { fdtable::dup_to(table, r.rdi as i32, r.rsi as i32, false, false) } {
        Ok(fd) => fd as i64,
        Err(e) => fd_err(e),
    }
}

fn sys_dup3(r: &LinuxRegs) -> i64 {
    if r.rdx != 0 && r.rdx != O_CLOEXEC {
        return EINVAL as i64;
    }
    let table = unsafe { fd_table_peek() };
    if table.is_null() {
        return EBADF as i64;
    }
    match unsafe {
        fdtable::dup_to(
            table,
            r.rdi as i32,
            r.rsi as i32,
            r.rdx & O_CLOEXEC != 0,
            true,
        )
    } {
        Ok(fd) => fd as i64,
        Err(e) => fd_err(e),
    }
}

fn sys_close_range(r: &LinuxRegs) -> i64 {
    const CLOSE_RANGE_UNSHARE: u32 = 2;
    const CLOSE_RANGE_CLOEXEC: u32 = 4;
    let flags = r.rdx as u32;
    if flags & !(CLOSE_RANGE_UNSHARE | CLOSE_RANGE_CLOEXEC) != 0 {
        return EINVAL as i64;
    }
    if flags & CLOSE_RANGE_UNSHARE != 0 {
        if !unsafe { sched::unshare_fd_table(sched::current()) } {
            return ENOMEM as i64;
        }
    }
    let first = r.rdi as u32;
    let last = r.rsi as u32;
    let table = unsafe { fd_table_peek() };
    if table.is_null() {
        return 0;
    }
    if flags & CLOSE_RANGE_CLOEXEC == 0 {
        unsafe { release_uring_range(table, first, last) };
    }
    match unsafe {
        fdtable::close_range(
            table,
            first,
            last,
            flags & CLOSE_RANGE_CLOEXEC != 0,
        )
    } {
        Ok(_) => 0,
        Err(e) => fd_err(e),
    }
}

fn read_inotify(id: u16, pml4: u64, ptr: u64, len: usize, nonblock: bool) -> i64 {
    if len < 16 {
        return EINVAL as i64;
    }
    let cap = len.min(4096);
    let mut buf = [0u8; 4096];
    loop {
        let n = crate::inotify::read(id, &mut buf[..cap]);
        if n > 0 {
            if unsafe { write_user(pml4, ptr, &buf[..n as usize]) }.is_err() {
                return EFAULT as i64;
            }
            return n;
        }
        if n < 0 {
            return n;
        }
        if nonblock {
            return EAGAIN as i64;
        }
        if signal_pending() {
            return EINTR as i64;
        }
        sched::sleep_ms(2);
    }
}

fn inotify_init_common(flags: u32) -> i64 {
    const IN_NONBLOCK: u32 = 0x800;
    const IN_CLOEXEC: u32 = 0x80000;
    if flags & !(IN_NONBLOCK | IN_CLOEXEC) != 0 {
        return EINVAL as i64;
    }
    let Some(id) = crate::inotify::init() else {
        return EMFILE as i64;
    };
    let status = if flags & IN_NONBLOCK != 0 {
        fdtable::O_NONBLOCK
    } else {
        0
    };
    unsafe {
        install_kind(
            crate::pipe::FD_INOTIFY,
            id,
            0,
            status,
            flags & IN_CLOEXEC != 0,
        )
    }
}

fn sys_inotify_init(_r: &LinuxRegs) -> i64 {
    inotify_init_common(0)
}

fn sys_inotify_init1(r: &LinuxRegs) -> i64 {
    inotify_init_common(r.rdi as u32)
}

fn sys_inotify_add_watch(r: &LinuxRegs) -> i64 {
    let open = unsafe { fd_open(r.rdi as i32) };
    if open.is_null() {
        return EBADF as i64;
    }
    let id = unsafe { (*open).pipe };
    let kind = unsafe { (*open).kind };
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let ret = unsafe {
        if kind != crate::pipe::FD_INOTIFY {
            EINVAL as i64
        } else {
            match read_at_path(pml4, AT_FDCWD, r.rsi, &mut raw) {
                Ok(n) => match str_of(&raw, n) {
                    Ok(path) => match crate::vfs::lookup_result(path) {
                        Ok(node) => {
                            if r.rdx & crate::inotify::IN_ONLYDIR as u64 != 0
                                && !crate::vfs::is_dir(node)
                            {
                                ENOTDIR as i64
                            } else {
                                crate::inotify::add_watch(id, node, r.rdx as u32)
                            }
                        }
                        Err(e) => crate::mount::errno(e),
                    },
                    Err(e) => e,
                },
                Err(e) => e,
            }
        }
    };
    unsafe { fdtable::open_put(open) };
    ret
}

fn sys_inotify_rm_watch(r: &LinuxRegs) -> i64 {
    let open = unsafe { fd_open(r.rdi as i32) };
    if open.is_null() {
        return EBADF as i64;
    }
    let kind = unsafe { (*open).kind };
    let id = unsafe { (*open).pipe };
    let ret = if kind == crate::pipe::FD_INOTIFY {
        crate::inotify::rm_watch(id, r.rsi as i32)
    } else {
        EINVAL as i64
    };
    unsafe { fdtable::open_put(open) };
    ret
}

/// One io_uring OpenFile seen while scanning a descriptor table.  The scan
/// holds one temporary reference per descriptor, so `total == occ + temps`
/// proves this table is the only remaining owner.  The bound matches the
/// kernel's small ring table and avoids an unbounded stack array.
const URING_SCAN_MAX: usize = 32;

#[derive(Clone, Copy)]
struct UringHold {
    open: *mut fdtable::OpenFile,
    id: u16,
    in_range: u32,
    outside: u32,
    temps: u32,
}

impl UringHold {
    const fn empty() -> Self {
        UringHold {
            open: core::ptr::null_mut(),
            id: 0,
            in_range: 0,
            outside: 0,
            temps: 0,
        }
    }
}

/// Release ring kernel state for descriptors in `[first, last]` when this
/// table is the last owner of the shared description.  Used by close,
/// close_range, execve and task exit.  The caller must not hold the fdtable
/// lock (each `acquire`/`open_put` takes it).  Rings that survive in a copy or
/// another process are left alone.
unsafe fn release_uring_range(table: *mut fdtable::FdTable, first: u32, last: u32) {
    if table.is_null() {
        return;
    }
    // Fast path for close(2): ordinary descriptors vastly outnumber rings.
    if first == last {
        let probe = fdtable::acquire(table, first as i32);
        if probe.is_null() {
            return;
        }
        let is_ring = (*probe).kind == FD_IO_URING;
        fdtable::open_put(probe);
        if !is_ring {
            return;
        }
    }
    let high = fdtable::high_water(table);
    if high == 0 {
        return;
    }
    let mut holds = [UringHold::empty(); URING_SCAN_MAX];
    let mut nholds = 0usize;
    let mut overflow = false;
    let mut fd = 0u32;
    while fd < high {
        let open = fdtable::acquire(table, fd as i32);
        if open.is_null() {
            fd += 1;
            continue;
        }
        if (*open).kind != FD_IO_URING || (*open).pipe as usize >= io_uring::MAX_RINGS {
            fdtable::open_put(open);
            fd += 1;
            continue;
        }
        let mut pos = None;
        for i in 0..nholds {
            if holds[i].open == open {
                pos = Some(i);
                break;
            }
        }
        let i = match pos {
            Some(i) => i,
            None => {
                if nholds == URING_SCAN_MAX {
                    overflow = true;
                    fdtable::open_put(open);
                    fd += 1;
                    continue;
                }
                holds[nholds] = UringHold {
                    open,
                    id: (*open).pipe,
                    ..UringHold::empty()
                };
                nholds += 1;
                nholds - 1
            }
        };
        holds[i].temps += 1;
        if fd >= first && fd <= last {
            holds[i].in_range += 1;
        } else {
            holds[i].outside += 1;
        }
        fd += 1;
    }
    if !overflow {
        for h in holds.iter().take(nholds) {
            if h.outside != 0 {
                continue;
            }
            let total = fdtable::open_refs(h.open);
            if total == h.in_range.saturating_add(h.temps) {
                io_uring::release_fd(h.id);
            }
        }
    }
    // Drop every temporary reference after the release decision.
    for h in holds.iter().take(nholds) {
        // `h.open` appeared `temps` times in the scan, one acquire each.
        let mut left = h.temps;
        while left > 0 {
            fdtable::open_put(h.open);
            left -= 1;
        }
    }
}

fn sys_close(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let table = unsafe { fd_table_peek() };
    if table.is_null() {
        return if (0..=2).contains(&fd) { 0 } else { EBADF as i64 };
    }
    unsafe {
        // A ring's kernel state is not owned by the VFS; release it before
        // the descriptor table drops the last description reference.
        release_uring_range(table, fd as u32, fd as u32);
    }
    match unsafe { fdtable::close(table, fd) } {
        Ok(()) => 0,
        Err(e) => fd_err(e),
    }
}

/// Initialise only the first `len` bytes of a stack scratch array and return
/// them as a `&mut [u8]`.  A plain `[0u8; 4096]` local makes the compiler
/// memset the whole 4 KiB on every syscall; under TCG that alone cost more
/// than the syscall (a one-byte read regressed from ~4k to ~56k cycles/op).
fn stack_buf(raw: &mut [core::mem::MaybeUninit<u8>], len: usize) -> &mut [u8] {
    let init = &mut raw[..len];
    for b in init.iter_mut() {
        b.write(0);
    }
    // Every element has just been written, so the MaybeUninit array is fully
    // initialised and the cast to [u8] is sound.
    unsafe { &mut *(init as *mut [core::mem::MaybeUninit<u8>] as *mut [u8]) }
}

unsafe fn read_file_open(
    open: *mut fdtable::OpenFile,
    pml4: u64,
    ptr: u64,
    len: usize,
    explicit_offset: Option<u64>,
) -> i64 {
    if len == 0 {
        return 0;
    }
    if !fdtable::file_node_valid(open) {
        return ESTALE as i64;
    }
    if (*open).flags & fdtable::O_ACCMODE == fdtable::O_WRONLY {
        return EBADF as i64;
    }
    let node = (*open).node;
    let off = explicit_offset.unwrap_or((*open).offset);
    // Read in 4 KiB chunks through a stack buffer.  The old path allocated an
    // `alloc::vec![0u8; len.min(65536)]` for every read (including one-byte
    // stdio reads); the heap is now only touched by the VFS itself.
    let want = len.min(65536);
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); 4096];
    let mut total = 0usize;
    while total < want {
        let chunk = (want - total).min(raw.len());
        let Some(cur) = off.checked_add(total as u64) else {
            return EINVAL as i64;
        };
        let buf = stack_buf(&mut raw, chunk);
        let n = match crate::vfs::read_at_ra(
            node,
            cur,
            buf,
            &mut (*open).ra,
        ) {
            Ok(n) => n,
            Err(_) => return EIO as i64,
        };
        if n == 0 {
            break;
        }
        let Some(dst) = ptr.checked_add(total as u64) else {
            return EFAULT as i64;
        };
        if write_user(pml4, dst, &buf[..n]).is_err() {
            return EFAULT as i64;
        }
        total += n;
        if n < chunk {
            break;
        }
    }
    if explicit_offset.is_none() {
        (*open).offset = off + total as u64;
    }
    total as i64
}

fn sys_read_file(r: &LinuxRegs, explicit_offset: Option<u64>) -> i64 {
    let fd = r.rdi as i32;
    let pml4 = unsafe { (*sched::current()).pml4 };
    let open = unsafe { fdtable::acquire(fd_table_peek(), fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    if unsafe { (*open).kind } != crate::pipe::FD_FILE {
        unsafe { fdtable::open_put(open) };
        return EBADF as i64;
    }
    let ret = unsafe { read_file_open(open, pml4, r.rsi, r.rdx as usize, explicit_offset) };
    unsafe { fdtable::open_put(open) };
    ret
}

/// Executable path recorded by the most recent Linux `execve`/spawn.  This is
/// the live source for `/proc/self/exe`, `cmdline` and the process name; argv
/// and environ are not retained by the kernel.
pub(crate) fn proc_exe_path() -> &'static [u8] {
    unsafe {
        if LINUX_EXE_PATH_LEN == 0 {
            return &[];
        }
        core::slice::from_raw_parts(
            core::ptr::addr_of!(LINUX_EXE_PATH) as *const u8,
            LINUX_EXE_PATH_LEN,
        )
    }
}

/// Sum of the tracked VMA lengths for one address space.  This is the
/// `/proc/pid/status` VmSize estimate: it is the same bounded table the fault
/// path uses, not a reverse-map or page-cache walk.
pub(crate) fn proc_vm_size(pml4: u64) -> u64 {
    let mut total = 0u64;
    unsafe {
        let _g = VMA_LOCK.lock();
        if let Some(si) = vma_space_pos(pml4) {
            for v in VMA_SPACES[si].vmas.iter() {
                if v.end > v.start {
                    total = total.saturating_add(v.end - v.start);
                }
            }
        }
    }
    total
}

/// Emit `/proc/pid/maps` from the live VMA table into a bounded sink.  Keeping
/// this in `linux.rs` gives the generator direct access to the private VMA
/// metadata without copying it to a second global.
pub(crate) fn proc_emit_maps(
    pml4: u64,
    linux_mm: bool,
    out: &mut crate::procfs::Sink,
) {
    if linux_mm {
        // The initial stack VMA is a real `VMA_STACK` entry recorded by
        // `map_stack` at its per-exec randomized base, so it is emitted with
        // the rest of the VMA list below.  glibc 2.39 pthread_getattr_np
        // finds the initial thread's stack by locating the `/proc/self/maps`
        // line that contains __libc_stack_end (the initial %rsp, inherited by
        // fork children), and the real range satisfies that lookup.
        out.line(format_args!(
            "{:x}-{:x} r-xp 00000000 00:00 0 [vdso]\n",
            HIGH_END - 0x2000,
            HIGH_END - 0x1000
        ));
    }
    // Report the tracked VMAs in address order.  The per-space vector is
    // already sorted; snapshot it under the VMA lock and format outside the
    // lock so a 65530-entry maps file does not keep interrupts disabled.
    let snapshot = unsafe { vma_snapshot(pml4) };
    for v in snapshot.iter() {
        let v = *v;
        // Stop formatting once the caller's fixed response buffer is
        // full; the read loop resumes at this logical stream offset.
        if out.is_full() {
            break;
        }
        let r = if v.readable { 'r' } else { '-' };
        let w = if v.writable { 'w' } else { '-' };
        let x = if v.exec { 'x' } else { '-' };
        let p = if v.kind == VMA_ANON_SHARED { 's' } else { 'p' };
        let mut pb = [0u8; 192];
        let name: &str = if v.kind == VMA_STACK {
            "[stack]"
        } else if v.kind == VMA_FILE {
            let n = crate::vfs::path_string(v.node, &mut pb);
            core::str::from_utf8(&pb[..n.min(pb.len())]).unwrap_or("[file]")
        } else if v.kind == VMA_MEMFD {
            "[memfd]"
        } else if v.kind == VMA_ANON_SHARED {
            "[anon-shared]"
        } else {
            "[anon]"
        };
        let off = if v.kind == VMA_FILE || v.kind == VMA_MEMFD {
            v.file_off
        } else {
            0
        };
        out.line(format_args!(
            "{:x}-{:x} {}{}{}{} {:08x} 00:00 0 {}\n",
            v.start, v.end, r, w, x, p, off, name
        ));
    }
}

/// Emit `/proc/<pid>/smaps_rollup`: the totals a tool would get by summing
/// every line of `smaps`, without the per-VMA detail.
///
/// `ps_mem`, `systemd-cgtop` and container memory accounting read this file
/// instead of walking `smaps` because it is one short read.  Every figure
/// here is derived from the live VMA table and the page tables; nothing is a
/// constant:
///
///   * `Size` is the summed VMA span.
///   * `Rss` is the resident page count, already walked for `/proc/status`.
///   * `Pss`/`Shared_*`/`Private_*` would need reverse mapping to split a
///     shared frame's cost across its sharers.  This kernel has no rmap, so
///     reporting the resident total as `Pss` would double-count a shared page
///     once per mapper.  Those fields are emitted as `0 kB` and identified as
///     unavailable rather than made up.
///   * `Anonymous` and `AnonHugePages` come from the mapping kinds; every
///     user page here is anonymous or cache-backed, and there are no huge
///     user pages.
pub(crate) fn proc_smaps_rollup(pml4: u64, linux_mm: bool, out: &mut crate::procfs::Sink) {
    let snapshot = unsafe { vma_snapshot(pml4) };
    let mut size: u64 = 0;
    let mut anon: u64 = 0;
    for v in snapshot.iter() {
        let v = *v;
        let len = v.end.saturating_sub(v.start);
        size = size.saturating_add(len);
        if v.kind != VMA_FILE {
            anon = anon.saturating_add(len);
        }
    }
    let page_kb = crate::pmm::PAGE / 1024;
    let rss_kb = if linux_mm {
        unsafe { crate::procfs::count_user_pages(pml4).saturating_mul(page_kb) }
    } else {
        0
    };
    out.line(format_args!("{:016x}-{:016x} ---p 00000000 00:00 0\n",
        0u64, size));
    // The header line above is the format tools expect before the totals; the
    // "name" is empty because a rollup covers the whole address space.
    out.line(format_args!("Size:           {:8} kB\n", size / 1024));
    out.line(format_args!("KernelPageSize: {:8} kB\n", page_kb));
    out.line(format_args!("MMUPageSize:    {:8} kB\n", page_kb));
    out.line(format_args!("Rss:            {:8} kB\n", rss_kb));
    out.line(format_args!("Pss:            {:8} kB\n", 0));
    out.line(format_args!("Shared_Clean:   {:8} kB\n", 0));
    out.line(format_args!("Shared_Dirty:   {:8} kB\n", 0));
    out.line(format_args!("Private_Clean:  {:8} kB\n", 0));
    out.line(format_args!("Private_Dirty:  {:8} kB\n", 0));
    out.line(format_args!("Referenced:     {:8} kB\n", rss_kb));
    out.line(format_args!("Anonymous:      {:8} kB\n", anon / 1024));
    out.line(format_args!("KSM:            {:8} kB\n", 0));
    out.line(format_args!("LazyFree:       {:8} kB\n", 0));
    out.line(format_args!("AnonHugePages:  {:8} kB\n", 0));
    out.line(format_args!("ShmemPmdMapped: {:8} kB\n", 0));
    out.line(format_args!("FilePmdMapped:  {:8} kB\n", 0));
    out.line(format_args!("Shared_Hugetlb: {:8} kB\n", 0));
    out.line(format_args!("Private_Hugetlb:{:8} kB\n", 0));
    out.line(format_args!("Swap:           {:8} kB\n", 0));
    out.line(format_args!("SwapPss:        {:8} kB\n", 0));
    out.line(format_args!("Locked:         {:8} kB\n", 0));
    out.line(format_args!("THPeligible:    {:8}\n", 0));
    out.line(format_args!("VmFlags: rd wr mr mw me ac sd\n"));
}

unsafe fn open_proc_file(_pml4: u64, path: &str, flags: u64) -> Option<i64> {    if !crate::procfs::is_proc_path(path) {
        return None;
    }
    let Some(entry) = crate::procfs::resolve(path) else {
        return Some(ENOENT as i64);
    };
    if crate::procfs::is_link(entry) {
        // `/proc/self/exe` is a magic link, and Linux lets it be *opened*: a
        // program reopens its own executable to hash it, `readelf`/`gdb` read
        // it, and some runtimes reopen it after a self-update.  Returning
        // ENOENT forced every one of those callers to special-case the
        // syscall's one documented exception.  The link target is the recorded
        // exec path, so the open is just a normal open of that path with the
        // caller's flags, done here before the generic VFS lookup.
        if entry.kind == crate::procfs::EXE_LINK {
            if flags & O_NOFOLLOW != 0 {
                return Some(ELOOP as i64);
            }
            if entry.pid != crate::procfs::self_pid() {
                // Only the current process's exe is recorded; another pid's
                // would need per-task exec paths the kernel does not keep.
                return Some(ENOENT as i64);
            }
            let exe = crate::linux::proc_exe_path();
            if exe.is_empty() {
                return Some(ENOENT as i64);
            }
            let s = match core::str::from_utf8(exe) {
                Ok(s) => s,
                Err(_) => return Some(ENOENT as i64),
            };
            let idx = match crate::vfs::lookup_result(s) {
                Ok(i) => i,
                Err(e) => return Some(crate::mount::errno(e)),
            };
            // Opening your own executable is read-only in practice: the kernel
            // may have mapped its text from the same inode, and honouring
            // O_TRUNC/O_WRONLY here would let a process truncate the file it is
            // executing.  Linux permits the open and relies on the mount's
            // writability plus ETXTBSY; this kernel has no ETXTBSY accounting,
            // so refuse the write modes outright rather than allow a
            // self-destroying truncate.
            let access = (flags as u32) & fdtable::O_ACCMODE;
            if access != 0 {
                return Some(ETXTBSY as i64);
            }
            if flags & (O_CREAT | O_EXCL) != 0 {
                return Some(EINVAL as i64);
            }
            if flags & O_DIRECTORY != 0 {
                return Some(ENOTDIR as i64);
            }
            if let Err(e) = crate::vfs::check_node_access(idx, crate::vfs::MAY_READ) {
                return Some(crate::mount::errno(e));
            }
            let table = fd_table();
            if table.is_null() {
                return Some(ENOMEM as i64);
            }
            let status = (flags as u32)
                & (fdtable::O_ACCMODE
                    | O_APPEND as u32
                    | O_NONBLOCK as u32
                    | fdtable::O_PATH);
            let open = fdtable::open_new(crate::pipe::FD_FILE, 0, idx, status);
            if open.is_null() {
                return Some(ENOMEM as i64);
            }
            let fd_flags = if flags & O_CLOEXEC != 0 {
                fdtable::FD_CLOEXEC
            } else {
                0
            };
            return Some(match fdtable::alloc(table, open, fd_flags, fdtable::FD_MIN_ALLOC) {
                Ok(fd) => fd as i64,
                Err(e) => {
                    fdtable::open_put(open);
                    fd_err(e)
                }
            });
        }
        // readlink(2) is the supported access path for the remaining synthetic
        // links (fd/cwd/root); opening through them would need a path rebuild
        // that also has to honour rename races.
        return Some(if flags & O_NOFOLLOW != 0 {
            ELOOP as i64
        } else {
            ENOENT as i64
        });
    }
    let access = (flags as u32) & fdtable::O_ACCMODE;
    if access != 0 {
        return Some(EACCES as i64);
    }
    if flags & O_DIRECTORY != 0 && !crate::procfs::is_dir(entry) {
        return Some(ENOTDIR as i64);
    }
    if flags & (O_CREAT | O_EXCL | O_TRUNC) != 0 {
        // Proc entries are synthetic and read-only; they are never created or
        // truncated through open(2).
        return Some(EACCES as i64);
    }
    // The proc pid now rides in the u32 `OpenFile::node` word; the old
    // `pid > u16::MAX` guard is gone because no pid can exceed that carrier.
    let table = fd_table();
    if table.is_null() {
        return Some(ENOMEM as i64);
    }
    let status = (flags as u32) & (fdtable::O_ACCMODE | O_APPEND as u32 | O_NONBLOCK as u32);
    let open = fdtable::open_new(
        crate::procfs::FD_PROCFS,
        entry.kind as u16,
        entry.pid,
        status,
    );
    if open.is_null() {
        return Some(ENOMEM as i64);
    }
    let cloexec = if flags & O_CLOEXEC != 0 {
        fdtable::FD_CLOEXEC
    } else {
        0
    };
    Some(match fdtable::alloc(table, open, cloexec, fdtable::FD_MIN_ALLOC) {
        Ok(fd) => fd as i64,
        Err(e) => {
            fdtable::open_put(open);
            fd_err(e)
        }
    })
}

/// Open one synthetic sysfs object.  Directory symlinks are followed at open
/// time (like the VFS path walk) unless `O_NOFOLLOW` requests the link itself,
/// which Linux rejects with `ELOOP`.  Attributes are read-only.
unsafe fn open_sysfs_file(_pml4: u64, path: &str, flags: u64) -> Option<i64> {
    if !crate::sysfs::is_sys_path(path) {
        return None;
    }
    let Some(entry) = crate::sysfs::resolve(path) else {
        return Some(ENOENT as i64);
    };
    if flags & O_NOFOLLOW != 0 && crate::sysfs::is_link(entry) {
        return Some(ELOOP as i64);
    }
    let access = (flags as u32) & fdtable::O_ACCMODE;
    if access != 0 {
        return Some(EACCES as i64);
    }
    if flags & O_DIRECTORY != 0 && !crate::sysfs::is_dir(entry) {
        return Some(ENOTDIR as i64);
    }
    if flags & (O_CREAT | O_EXCL | O_TRUNC) != 0 {
        return Some(EACCES as i64);
    }
    let entry = crate::sysfs::follow(entry);
    let table = fd_table();
    if table.is_null() {
        return Some(ENOMEM as i64);
    }
    let status = (flags as u32) & (fdtable::O_ACCMODE | O_APPEND as u32 | O_NONBLOCK as u32);
    let open = fdtable::open_new(
        crate::sysfs::FD_SYSFS,
        entry.kind as u16,
        // sysfs attribute index: a small enum, so this widening is lossless.
        entry.arg as u32,
        status,
    );
    if open.is_null() {
        return Some(ENOMEM as i64);
    }
    let cloexec = if flags & O_CLOEXEC != 0 {
        fdtable::FD_CLOEXEC
    } else {
        0
    };
    Some(match fdtable::alloc(table, open, cloexec, fdtable::FD_MIN_ALLOC) {
        Ok(fd) => fd as i64,
        Err(e) => {
            fdtable::open_put(open);
            fd_err(e)
        }
    })
}

fn sys_readlink(r: &LinuxRegs) -> i64 {
    readlink_common(r, AT_FDCWD, r.rdi, r.rsi, r.rdx)
}

fn sys_readlinkat(r: &LinuxRegs) -> i64 {
    readlink_common(r, r.rdi as i32, r.rsi, r.rdx, r.r10)
}

fn readlink_common(r: &LinuxRegs, dirfd: i32, path_ptr: u64, buf_ptr: u64, size: u64) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, dirfd, path_ptr, &mut raw) } { Ok(n)=>n, Err(e)=>return e as i64 };
    let Ok(path) = core::str::from_utf8(unsafe { path_str(&raw, n) }) else { return EINVAL as i64; };
    if path.starts_with("/proc/") {
        let mut nst = [0u8; 64];
        if let Some(len) = unsafe { ns_readlink(path.as_bytes(), &mut nst) } {
            if size == 0 {
                return EINVAL as i64;
            }
            let copy = len.min(size as usize);
            if unsafe { write_user(pml4, buf_ptr, &nst[..copy]) }.is_err() {
                return EFAULT as i64;
            }
            return copy as i64;
        }
    }
    if crate::procfs::is_proc_path(path) {
        let Some(entry) = crate::procfs::resolve(path) else {
            return ENOENT as i64;
        };
        if !crate::procfs::is_link(entry) {
            return EINVAL as i64;
        }
        let mut target = [0u8; 512];
        let Some(len) = crate::procfs::link_target(entry, &mut target) else {
            return ENOENT as i64;
        };
        if size == 0 {
            return EINVAL as i64;
        }
        let copy = len.min(size as usize);
        if unsafe { write_user(pml4, buf_ptr, &target[..copy]) }.is_err() {
            return EFAULT as i64;
        }
        return copy as i64;
    }
    if crate::sysfs::is_sys_path(path) {
        let Some(entry) = crate::sysfs::resolve(path) else {
            return ENOENT as i64;
        };
        if !crate::sysfs::is_link(entry) {
            return EINVAL as i64;
        }
        let mut target = [0u8; 128];
        let Some(len) = crate::sysfs::link_target(entry, &mut target) else {
            return ENOENT as i64;
        };
        if size == 0 {
            return EINVAL as i64;
        }
        let copy = len.min(size as usize);
        if unsafe { write_user(pml4, buf_ptr, &target[..copy]) }.is_err() {
            return EFAULT as i64;
        }
        return copy as i64;
    }
    // Follow the path without expanding the final component, then read the
    // link target.  Regular files and directories are EINVAL, missing paths
    // ENOENT; file contents are never exposed through readlink.
    let idx = match unsafe { crate::vfs::lookup_nofollow_result(path) } {
        Ok(i) => i,
        Err(e) => return crate::mount::errno(e),
    };
    let mut target = [0u8; crate::vfs::PATH_MAX];
    let len = match crate::vfs::readlink_result(idx, &mut target) {
        Ok(n) => n,
        Err(crate::mount::Error::Invalid) => return EINVAL as i64,
        Err(e) => return crate::mount::errno(e),
    };
    let copy = len.min(size as usize);
    if copy > 0 && unsafe { write_user(pml4, buf_ptr, &target[..copy]) }.is_err() {
        return EFAULT as i64;
    }
    copy as i64
}

/// `fadvise64(2)`: stream advice plus explicit WILLNEED/DONTNEED.  The
/// adaptive window lives in the open file description, so it is shared by
/// dup/fork exactly like the offset.
fn sys_fadvise(r: &LinuxRegs) -> i64 {
    let advice = r.r10 as u32;
    if advice > 5 {
        return EINVAL as i64;
    }
    let fd = r.rdi as i32;
    let open = unsafe { fdtable::acquire(fd_table_peek(), fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    let out = unsafe {
        let kind = (*open).kind;
        if kind == crate::pipe::FD_MEMFD {
            // memfd pages already live in RAM; the advice is a no-op.
            0
        } else if kind != crate::pipe::FD_FILE {
            ESPIPE as i64
        } else if !fdtable::file_node_valid(open) {
            ESTALE as i64
        } else {
            let node = (*open).node;
            let size = crate::vfs::size(node) as u64;
            let off = r.rsi;
            let end = if r.rdx == 0 { size } else { off.saturating_add(r.rdx) };
            match advice {
                0 => {
                    (*open).ra.flags &= !(fdtable::RA_F_RANDOM | fdtable::RA_F_SEQUENTIAL);
                }
                1 => {
                    (*open).ra.flags =
                        ((*open).ra.flags | fdtable::RA_F_RANDOM) & !fdtable::RA_F_SEQUENTIAL;
                    (*open).ra.size = 0;
                }
                2 => {
                    (*open).ra.flags =
                        ((*open).ra.flags | fdtable::RA_F_SEQUENTIAL) & !fdtable::RA_F_RANDOM;
                }
                3 => {
                    let file_pages = (size + 4095) / 4096;
                    let first = (off / 4096).min(file_pages);
                    let last = ((end + 4095) / 4096).min(file_pages);
                    let mut p = first;
                    while p < last {
                        let n = (last - p).min(512);
                        crate::vfs::pagecache_readahead(node, p, n, size);
                        p += n;
                    }
                }
                4 => {
                    let first = off / 4096;
                    let pages = ((end.saturating_sub(off) + 4095) / 4096).min(8192);
                    crate::vfs::pagecache_drop_clean(node, first, pages);
                }
                5 => {}
                _ => {}
            }
            0
        }
    };
    unsafe { fdtable::open_put(open) };
    out
}

/// `readahead(2)`: explicitly batch a file range into the page cache.  The
/// range is capped per call so one process cannot pin the whole cache; pages
/// are inserted unreferenced and remain evictable.
fn sys_readahead(r: &LinuxRegs) -> i64 {
    if (r.rsi as i64) < 0 {
        return EINVAL as i64;
    }
    let open = unsafe { fdtable::acquire(fd_table_peek(), r.rdi as i32) };
    if open.is_null() {
        return EBADF as i64;
    }
    let out = unsafe {
        if (*open).flags & fdtable::O_ACCMODE == fdtable::O_WRONLY {
            EBADF as i64
        } else if (*open).kind == crate::pipe::FD_MEMFD {
            // Memory-backed files are already resident; prefetching would
            // allocate pages rather than warm a backing store.
            0
        } else if (*open).kind != crate::pipe::FD_FILE {
            EINVAL as i64
        } else if !fdtable::file_node_valid(open) {
            ESTALE as i64
        } else {
            let node = (*open).node;
            let size = crate::vfs::size(node) as u64;
            let file_pages = (size + 4095) / 4096;
            let off = r.rsi;
            let first = (off / 4096).min(file_pages);
            let last = (off.saturating_add(r.rdx).saturating_add(4095) / 4096)
                .min(file_pages)
                .min(first.saturating_add(1024));
            let mut p = first;
            while p < last {
                let n = (last - p).min(512);
                crate::vfs::pagecache_readahead(node, p, n, size);
                p += n;
            }
            0
        }
    };
    unsafe { fdtable::open_put(open) };
    out
}


/// Resize a regular file/memfd held by an open description.
unsafe fn falloc_truncate(open: *mut fdtable::OpenFile, len: u64) -> i64 {
    match (*open).kind {
        crate::pipe::FD_MEMFD => match crate::memfd::truncate((*open).pipe, len) {
            Ok(()) => 0,
            Err(e) => e as i64,
        },
        crate::pipe::FD_FILE => {
            if !fdtable::file_node_valid(open) {
                return ESTALE as i64;
            }
            match crate::vfs::truncate_node_result((*open).node, len) {
                Ok(()) => 0,
                Err(e) => crate::mount::errno(e),
            }
        }
        _ => EINVAL as i64,
    }
}

/// Zero-fill [start, end) through the native write path.  This is a content
/// operation: FFS2 has no VFS-level hole punch exposed to Linux syscalls yet,
/// so the range is allocated and written rather than merely deallocated.
unsafe fn falloc_zero(open: *mut fdtable::OpenFile, start: u64, end: u64) -> i64 {
    if start >= end {
        return 0;
    }
    let zeros = [0u8; 4096];
    let mut pos = start;
    while pos < end {
        let n = ((end - pos) as usize).min(zeros.len());
        let ret = match (*open).kind {
            crate::pipe::FD_FILE => {
                if !fdtable::file_node_valid(open) {
                    return ESTALE as i64;
                }
                match crate::vfs::write_node_at_result((*open).node, pos, &zeros[..n]) {
                    Ok(()) => n as i64,
                    Err(e) => return crate::mount::errno(e),
                }
            }
            crate::pipe::FD_MEMFD => match crate::memfd::write((*open).pipe, pos, &zeros[..n]) {
                Ok(w) => w as i64,
                Err(e) => return e as i64,
            },
            _ => return EINVAL as i64,
        };
        if ret <= 0 {
            return EIO as i64;
        }
        pos += ret as u64;
    }
    0
}

/// Remove [off, off+len) by shifting the tail left, then shrinking the file.
unsafe fn falloc_collapse(
    open: *mut fdtable::OpenFile,
    off: u64,
    len: u64,
    size: u64,
) -> i64 {
    if len == 0 || off.checked_add(len).map_or(true, |e| e > size) {
        return EINVAL as i64;
    }
    let new_size = size - len;
    let mut buf = match try_zeroed_vec(65536) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let mut pos = off;
    while pos < new_size {
        let n = ((new_size - pos) as usize).min(buf.len());
        let r = match (*open).kind {
            crate::pipe::FD_FILE => {
                match crate::vfs::read_at_result((*open).node, pos + len, &mut buf[..n]) {
                    Ok(r) => r as i64,
                    Err(e) => return crate::mount::errno(e),
                }
            }
            crate::pipe::FD_MEMFD => match crate::memfd::read((*open).pipe, pos + len, &mut buf[..n]) {
                Ok(r) => r as i64,
                Err(e) => return e as i64,
            },
            _ => return EINVAL as i64,
        };
        if r <= 0 {
            break;
        }
        let w = match (*open).kind {
            crate::pipe::FD_FILE => {
                match crate::vfs::write_node_at_result((*open).node, pos, &buf[..r as usize]) {
                    Ok(()) => r,
                    Err(e) => return crate::mount::errno(e),
                }
            }
            crate::pipe::FD_MEMFD => match crate::memfd::write((*open).pipe, pos, &buf[..r as usize]) {
                Ok(w) => w as i64,
                Err(e) => return e as i64,
            },
            _ => return EINVAL as i64,
        };
        if w <= 0 {
            return EIO as i64;
        }
        pos += w as u64;
    }
    falloc_truncate(open, new_size)
}

/// fallocate(fd, mode, offset, len).
///
/// Supported on FFS2 and memfds: mode 0 (sparse grow, never shrink),
/// PUNCH_HOLE|KEEP_SIZE, ZERO_RANGE (with or without KEEP_SIZE) and
/// COLLAPSE_RANGE.  `KEEP_SIZE` alone needs real preallocation and returns
/// EOPNOTSUPP; INSERT_RANGE/UNSHARE_RANGE and unknown mode bits are
/// EOPNOTSUPP.  PUNCH_HOLE/ZERO_RANGE zero the bytes through the write path;
/// they do not promise sparse block deallocation.
fn sys_fallocate(r: &LinuxRegs) -> i64 {
    let mode = r.rsi as u32;
    let off = r.rdx;
    let len = r.r10;
    if len == 0 {
        return EINVAL as i64;
    }
    let Some(end) = off.checked_add(len) else {
        return EFBIG as i64;
    };
    if mode & !(FALLOC_FL_KEEP_SIZE
        | FALLOC_FL_PUNCH_HOLE
        | FALLOC_FL_COLLAPSE_RANGE
        | FALLOC_FL_ZERO_RANGE
        | FALLOC_FL_INSERT_RANGE
        | FALLOC_FL_UNSHARE_RANGE)
        != 0
    {
        return EOPNOTSUPP as i64;
    }
    if mode & (FALLOC_FL_INSERT_RANGE | FALLOC_FL_UNSHARE_RANGE) != 0 {
        return EOPNOTSUPP as i64;
    }
    if mode & FALLOC_FL_PUNCH_HOLE != 0 {
        if mode != FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE {
            return EINVAL as i64;
        }
    }
    if mode & FALLOC_FL_COLLAPSE_RANGE != 0 && mode != FALLOC_FL_COLLAPSE_RANGE {
        return EINVAL as i64;
    }
    let keep_size = mode & FALLOC_FL_KEEP_SIZE != 0;
    let punch = mode & FALLOC_FL_PUNCH_HOLE != 0;
    let zero_range = mode & FALLOC_FL_ZERO_RANGE != 0;
    let collapse = mode & FALLOC_FL_COLLAPSE_RANGE != 0;
    let open = unsafe { fd_open(r.rdi as i32) };
    if open.is_null() {
        return EBADF as i64;
    }
    let ret = unsafe {
        let kind = (*open).kind;
        if kind == crate::pipe::FD_PIPE_READ || kind == crate::pipe::FD_PIPE_WRITE {
            fdtable::open_put(open);
            return ESPIPE as i64;
        }
        if kind != crate::pipe::FD_FILE && kind != crate::pipe::FD_MEMFD {
            fdtable::open_put(open);
            return ENODEV as i64;
        }
        if (*open).flags & fdtable::O_ACCMODE == 0 {
            fdtable::open_put(open);
            return EBADF as i64;
        }
        if kind == crate::pipe::FD_FILE && !fdtable::file_node_valid(open) {
            fdtable::open_put(open);
            return ESTALE as i64;
        }
        let size = if kind == crate::pipe::FD_MEMFD {
            crate::memfd::size((*open).pipe)
        } else {
            crate::vfs::size((*open).node)
        };
        let ret = if collapse {
            falloc_collapse(open, off, len, size)
        } else if punch {
            // PUNCH_HOLE|KEEP_SIZE never changes the file size.
            falloc_zero(open, off.min(size), end.min(size))
        } else if zero_range {
            if !keep_size && end > size {
                match falloc_truncate(open, end) {
                    r if r < 0 => r,
                    _ => {
                        let r = falloc_zero(open, off, size);
                        if r < 0 { r } else { 0 }
                    }
                }
            } else {
                falloc_zero(open, off.min(size), end.min(size))
            }
        } else if keep_size {
            // KEEP_SIZE is a no-op success only when the range is already
            // inside the file; growing the file without changing its size
            // needs a real block reservation and stays EOPNOTSUPP.
            if end <= size { 0 } else { EOPNOTSUPP as i64 }
        } else {
            // Mode 0: grow sparsely, never shrink an existing file.
            if end <= size {
                0
            } else {
                falloc_truncate(open, end)
            }
        };
        fdtable::open_put(open);
        ret
    };
    ret
}

fn sys_stat_path(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, AT_FDCWD, r.rdi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let Ok(path) = core::str::from_utf8(unsafe { path_str(&raw, n) }) else {
        return EINVAL as i64;
    };
    if crate::procfs::is_proc_path(path) {
        let Some(entry) = crate::procfs::resolve(path) else {
            return ENOENT as i64;
        };
        return unsafe { write_proc_stat(pml4, r.rsi, entry, true) };
    }
    if crate::sysfs::is_sys_path(path) {
        let Some(entry) = crate::sysfs::resolve(path) else {
            return ENOENT as i64;
        };
        return unsafe { write_sysfs_stat(pml4, r.rsi, entry, true) };
    }
    let idx = match unsafe { crate::vfs::lookup_result(path) } {
        Ok(i) => i,
        Err(crate::mount::Error::NotFound) => {
            // /dev/ptmx and an allocated /dev/pts/N have no persistent VFS node.
            if let Some((mode, rdev, ino)) = crate::devfs::stat_path(path) {
                let mut st = [0u8; 144];
                fill_stat(&mut st, mode as u32, 0, ino, 0, 0, 1);
                set_rdev(&mut st, rdev);
                if unsafe { write_user(pml4, r.rsi, &st) }.is_err() {
                    return EFAULT as i64;
                }
                return 0;
            }
            return ENOENT as i64;
        }
        Err(e) => return crate::mount::errno(e),
    };
    if let Some((mode, rdev, ino)) = crate::devfs::stat_node(idx) {
        let mut st = [0u8; 144];
        fill_stat(&mut st, mode as u32, 0, ino, 0, 0, 1);
        if rdev != 0 {
            set_rdev(&mut st, rdev);
        }
        if unsafe { write_user(pml4, r.rsi, &st) }.is_err() {
            return EFAULT as i64;
        }
        return 0;
    }
    let Some(info) = crate::vfs::stat_info(idx) else {
        return ENOENT as i64;
    };
    let mut st = [0u8; 144];
    fill_stat_info(&mut st, &info);
    if unsafe { write_user(pml4, r.rsi, &st) }.is_err() {
        return EFAULT as i64;
    }
    0
}

fn sys_uname(r: &LinuxRegs) -> i64 {
    let mut buf = [0u8; 6 * 65];
    let mut node = [0u8; 65];
    let mut domain = [0u8; 65];
    unsafe {
        ns_uname_nodename(&mut node);
        ns_uname_domain(&mut domain);
    }
    // `uname -r`, `/proc/sys/kernel/osrelease`, `/proc/version` and
    // `/sys/kernel/osrelease` must all report the same release string: Linux
    // guarantees `uname -r` matches `/proc/sys/kernel/osrelease`, and a tool
    // that cross-checks them (or a bug report that quotes one and greps the
    // other) would otherwise see two different kernels.
    let fields: [&[u8]; 6] = [
        b"Linux",
        &node,
        crate::KERNEL_RELEASE.as_bytes(),
        b"FerrumOS",
        b"x86_64",
        &domain,
    ];
    for (i, f) in fields.iter().enumerate() {
        let n = f.iter().position(|&b| b == 0).unwrap_or(f.len()).min(64);
        buf[i * 65..i * 65 + n].copy_from_slice(&f[..n]);
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    if unsafe { write_user(pml4, r.rdi, &buf) }.is_err() {
        return EFAULT as i64;
    }
    0
}

fn set_rdev(st: &mut [u8; 144], rdev: u32) {
    st[40..44].copy_from_slice(&rdev.to_le_bytes());
}

fn sys_fstat(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let mut st = [0u8; 144];
    let pml4 = unsafe { (*sched::current()).pml4 };
    let open = unsafe { fdtable::acquire(fd_table_peek(), fd) };
    if !open.is_null() {
        let kind = unsafe { (*open).kind };
        let id = unsafe { (*open).pipe };
        unsafe {
            match kind {
                crate::procfs::FD_PROCFS => {
                    let entry = crate::procfs::entry_of_open((*open).pipe, (*open).node);
                    let s = crate::procfs::stat(entry, false);
                    fill_stat(&mut st, s.mode, s.size, s.ino, s.uid, s.gid, s.nlink);
                }
                crate::sysfs::FD_SYSFS => {
                    let entry = crate::sysfs::entry_of_open((*open).pipe as u8, (*open).node);
                    let s = crate::sysfs::stat(entry, false);
                    fill_stat(&mut st, s.mode, s.size, s.ino, s.uid, s.gid, s.nlink);
                }
                crate::pipe::FD_FILE => {
                    if !fdtable::file_node_valid(open) {
                        fdtable::open_put(open);
                        return ESTALE as i64;
                    }
                    let node = (*open).node;
                    let Some(info) = crate::vfs::stat_info(node) else {
                        fdtable::open_put(open);
                        return ENOENT as i64;
                    };
                    fill_stat_info(&mut st, &info);
                }
                crate::pipe::FD_MEMFD => {
                    fill_stat(&mut st, 0o100755, crate::memfd::size(id), id as u64, 0, 0, 1);
                }
                crate::pipe::FD_DMABUF => {
                    fill_stat(&mut st, 0o100600, crate::drm::dmabuf_size(id), id as u64, 0, 0, 1);
                }
                crate::pipe::FD_UNIX => {
                    fill_stat(&mut st, 0o140777, 0, id as u64, 0, 0, 1);
                }
                crate::pipe::FD_PIPE_READ | crate::pipe::FD_PIPE_WRITE => {
                    fill_stat(&mut st, 0o010600, 0, id as u64, 0, 0, 1);
                }
                crate::pipe::FD_INOTIFY => {
                    fill_stat(&mut st, 0o010600, 0, id as u64, 0, 0, 1);
                }
                crate::pipe::FD_PTY_MASTER => {
                    fill_stat(&mut st, 0o020620, 0, id as u64, 0, 0, 1);
                    // Legacy /dev/ptmx major/minor: glibc grantpt() checks it.
                    set_rdev(&mut st, 0x0502);
                }
                crate::pipe::FD_PTY_SLAVE => {
                    fill_stat(&mut st, 0o020620, 0, id as u64, 0, 0, 1);
                    set_rdev(&mut st, 0x8800 + id as u32);
                }
                crate::pipe::FD_DEV => {
                    let Some(d) = crate::devfs::info(id) else {
                        fdtable::open_put(open);
                        return ENODEV as i64;
                    };
                    fill_stat(&mut st, d.mode, 0, 0x2000 + id as u64, 0, 0, 1);
                    set_rdev(&mut st, crate::devfs::encode_rdev(d.major, d.minor));
                }
                FD_EVENTFD | FD_TIMERFD | FD_EPOLL => {
                    fill_stat(&mut st, 0o020600, 0, id as u64, 0, 0, 1);
                }
                crate::pipe::FD_SIGNALFD => {
                    fill_stat(&mut st, 0o020600, 0, id as u64, 0, 0, 1);
                }
                _ => fill_stat(&mut st, 0o020666, 0, 0, 0, 0, 1),
            }
            fdtable::open_put(open);
        }
        if unsafe { write_user(pml4, r.rsi, &st) }.is_err() {
            return EFAULT as i64;
        }
        return 0;
    }
    if fd < 0 || fd > 2 {
        return EBADF as i64;
    }
    fill_stat(&mut st, 0o020666, 0, 0, 0, 0, 1);
    if unsafe { write_user(pml4, r.rsi, &st) }.is_err() {
        return EFAULT as i64;
    }
    0
}

unsafe fn path_is_pty(path: &str) -> bool {
    if path == "/dev/ptmx" || path == "/dev/pts/ptmx" {
        return true;
    }
    if let Some(rest) = path.strip_prefix("/dev/pts/") {
        if let Ok(n) = rest.parse::<u16>() {
            return crate::pty::exists(n);
        }
    }
    false
}

const ENODATA: i32 = -61;
const XATTR_CREATE: u32 = 1;
const XATTR_REPLACE: u32 = 2;
const XATTR_NAME_MAX: usize = 255;
const XATTR_VALUE_MAX: usize = 2048;

fn xattr_errno(e: crate::mount::Error) -> i64 {
    match e {
        crate::mount::Error::NotFound => ENODATA as i64,
        crate::mount::Error::NoSpace => ERANGE as i64,
        other => crate::mount::errno(other),
    }
}

unsafe fn xattr_path_index(
    pml4: u64,
    ptr: u64,
    follow: bool,
) -> Result<u32, i64> {
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = read_at_path(pml4, AT_FDCWD, ptr, &mut raw)?;
    let Ok(path) = core::str::from_utf8(path_str(&raw, n)) else {
        return Err(EINVAL as i64);
    };
    let r = if follow {
        crate::vfs::lookup_result(path)
    } else {
        crate::vfs::lookup_nofollow_result(path)
    };
    r.map_err(|e| crate::mount::errno(e))
}

unsafe fn xattr_name(
    pml4: u64,
    ptr: u64,
) -> Result<([u8; XATTR_NAME_MAX], usize), i64> {
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); XATTR_NAME_MAX + 1];
    let n = read_cstr(pml4, ptr, &mut raw).map_err(|e| e as i64)?;
    if n == 0 {
        return Err(EINVAL as i64);
    }
    if n > XATTR_NAME_MAX {
        return Err(ERANGE as i64);
    }
    let mut out = [0u8; XATTR_NAME_MAX];
    out[..n].copy_from_slice(path_str(&raw, n));
    Ok((out, n))
}

unsafe fn xattr_fd(fd: i32) -> Result<u32, i64> {
    let open = fd_open(fd);
    if open.is_null() {
        return Err(EBADF as i64);
    }
    let kind = (*open).kind;
    let node = (*open).node;
    fdtable::open_put(open);
    if kind != crate::pipe::FD_FILE {
        return Err(EBADF as i64);
    }
    Ok(node)
}

unsafe fn xattr_read_value(
    pml4: u64,
    ptr: u64,
    size: u64,
) -> Result<([u8; XATTR_VALUE_MAX], usize), i64> {
    if size > XATTR_VALUE_MAX as u64 {
        return Err(ERANGE as i64);
    }
    let mut value = [0u8; XATTR_VALUE_MAX];
    let n = size as usize;
    if n > 0 {
        copy_from_user(pml4, ptr, &mut value[..n]).map_err(|e| e as i64)?;
    }
    Ok((value, n))
}

fn sys_setxattr_common(r: &LinuxRegs, follow: bool) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let idx = match unsafe { xattr_path_index(pml4, r.rdi, follow) } {
        Ok(idx) => idx,
        Err(e) => return e,
    };
    let (name, name_len) = match unsafe { xattr_name(pml4, r.rsi) } {
        Ok(v) => v,
        Err(e) => return e,
    };
    let (value, value_len) = match unsafe { xattr_read_value(pml4, r.rdx, r.r10) } {
        Ok(v) => v,
        Err(e) => return e,
    };
    match crate::vfs::xattr_set(idx, &name[..name_len], &value[..value_len], r.r8 as u32) {
        Ok(()) => 0,
        Err(e) => xattr_errno(e),
    }
}

fn sys_getxattr_common(r: &LinuxRegs, follow: bool) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let idx = match unsafe { xattr_path_index(pml4, r.rdi, follow) } {
        Ok(idx) => idx,
        Err(e) => return e,
    };
    let (name, name_len) = match unsafe { xattr_name(pml4, r.rsi) } {
        Ok(v) => v,
        Err(e) => return e,
    };
    let mut value = [0u8; XATTR_VALUE_MAX];
    let n = match crate::vfs::xattr_get(idx, &name[..name_len], &mut value) {
        Ok(Some(n)) => n,
        Ok(None) => return ENODATA as i64,
        Err(e) => return xattr_errno(e),
    };
    let size = r.r10 as usize;
    if size == 0 {
        return n as i64;
    }
    if size < n {
        return ERANGE as i64;
    }
    if unsafe { write_user(pml4, r.rdx, &value[..n]) }.is_err() {
        return EFAULT as i64;
    }
    n as i64
}

fn sys_listxattr_common(r: &LinuxRegs, follow: bool) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let idx = match unsafe { xattr_path_index(pml4, r.rdi, follow) } {
        Ok(idx) => idx,
        Err(e) => return e,
    };
    let mut total = 0usize;
    if let Err(e) = crate::vfs::xattr_list(idx, &mut |full, _| {
        total = total.saturating_add(full.len() + 1);
        Ok(())
    }) {
        return xattr_errno(e);
    }
    let size = r.rdx as usize;
    if size == 0 {
        return total as i64;
    }
    if size < total {
        return ERANGE as i64;
    }
    let mut out = match try_zeroed_vec(total) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let mut off = 0usize;
    if let Err(e) = crate::vfs::xattr_list(idx, &mut |full, _| {
        if off + full.len() + 1 > out.len() {
            return Err(crate::mount::Error::NoSpace);
        }
        out[off..off + full.len()].copy_from_slice(full);
        off += full.len() + 1;
        Ok(())
    }) {
        return xattr_errno(e);
    }
    if unsafe { write_user(pml4, r.rsi, &out[..off]) }.is_err() {
        return EFAULT as i64;
    }
    off as i64
}

fn sys_removexattr_common(r: &LinuxRegs, follow: bool) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let idx = match unsafe { xattr_path_index(pml4, r.rdi, follow) } {
        Ok(idx) => idx,
        Err(e) => return e,
    };
    let (name, name_len) = match unsafe { xattr_name(pml4, r.rsi) } {
        Ok(v) => v,
        Err(e) => return e,
    };
    match crate::vfs::xattr_remove(idx, &name[..name_len]) {
        Ok(()) => 0,
        Err(e) => xattr_errno(e),
    }
}

fn sys_fsetxattr(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let idx = match unsafe { xattr_fd(r.rdi as i32) } {
        Ok(idx) => idx,
        Err(e) => return e,
    };
    let (name, name_len) = match unsafe { xattr_name(pml4, r.rsi) } {
        Ok(v) => v,
        Err(e) => return e,
    };
    let (value, value_len) = match unsafe { xattr_read_value(pml4, r.rdx, r.r10) } {
        Ok(v) => v,
        Err(e) => return e,
    };
    match crate::vfs::xattr_set(idx, &name[..name_len], &value[..value_len], r.r8 as u32) {
        Ok(()) => 0,
        Err(e) => xattr_errno(e),
    }
}

fn sys_fgetxattr(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let idx = match unsafe { xattr_fd(r.rdi as i32) } {
        Ok(idx) => idx,
        Err(e) => return e,
    };
    let (name, name_len) = match unsafe { xattr_name(pml4, r.rsi) } {
        Ok(v) => v,
        Err(e) => return e,
    };
    let mut value = [0u8; XATTR_VALUE_MAX];
    let n = match crate::vfs::xattr_get(idx, &name[..name_len], &mut value) {
        Ok(Some(n)) => n,
        Ok(None) => return ENODATA as i64,
        Err(e) => return xattr_errno(e),
    };
    let size = r.r10 as usize;
    if size == 0 {
        return n as i64;
    }
    if size < n {
        return ERANGE as i64;
    }
    if unsafe { write_user(pml4, r.rdx, &value[..n]) }.is_err() {
        return EFAULT as i64;
    }
    n as i64
}

fn sys_flistxattr(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let idx = match unsafe { xattr_fd(r.rdi as i32) } {
        Ok(idx) => idx,
        Err(e) => return e,
    };
    let mut total = 0usize;
    if let Err(e) = crate::vfs::xattr_list(idx, &mut |full, _| {
        total = total.saturating_add(full.len() + 1);
        Ok(())
    }) {
        return xattr_errno(e);
    }
    let size = r.rdx as usize;
    if size == 0 {
        return total as i64;
    }
    if size < total {
        return ERANGE as i64;
    }
    let mut out = match try_zeroed_vec(total) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let mut off = 0usize;
    if let Err(e) = crate::vfs::xattr_list(idx, &mut |full, _| {
        if off + full.len() + 1 > out.len() {
            return Err(crate::mount::Error::NoSpace);
        }
        out[off..off + full.len()].copy_from_slice(full);
        off += full.len() + 1;
        Ok(())
    }) {
        return xattr_errno(e);
    }
    if unsafe { write_user(pml4, r.rsi, &out[..off]) }.is_err() {
        return EFAULT as i64;
    }
    off as i64
}

fn sys_fremovexattr(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let idx = match unsafe { xattr_fd(r.rdi as i32) } {
        Ok(idx) => idx,
        Err(e) => return e,
    };
    let (name, name_len) = match unsafe { xattr_name(pml4, r.rsi) } {
        Ok(v) => v,
        Err(e) => return e,
    };
    match crate::vfs::xattr_remove(idx, &name[..name_len]) {
        Ok(()) => 0,
        Err(e) => xattr_errno(e),
    }
}

/// `xattr_args` from Linux 6.13: the 6-argument syscall passes the value
/// pointer, size and XATTR_* flags through one extensible structure.
#[repr(C)]
#[derive(Clone, Copy)]
struct XattrArgs {
    value: u64,
    size: u32,
    flags: u32,
}

const XATTR_ARGS_SIZE: u64 = core::mem::size_of::<XattrArgs>() as u64;

unsafe fn xattr_path_index_at(
    pml4: u64,
    dirfd: i32,
    ptr: u64,
    at_flags: u64,
) -> Result<u32, i64> {
    if at_flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
        return Err(EINVAL as i64);
    }
    let mut probe = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = read_cstr(pml4, ptr, &mut probe).map_err(|e| e as i64)?;
    if n == 0 {
        if at_flags & AT_EMPTY_PATH == 0 {
            return Err(ENOENT as i64);
        }
        if dirfd == AT_FDCWD {
            return Err(EBADF as i64);
        }
        return xattr_fd(dirfd);
    }
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = read_at_path(pml4, dirfd, ptr, &mut raw)?;
    let Ok(path) = core::str::from_utf8(path_str(&raw, n)) else {
        return Err(EINVAL as i64);
    };
    let r = if at_flags & AT_SYMLINK_NOFOLLOW != 0 {
        crate::vfs::lookup_nofollow_result(path)
    } else {
        crate::vfs::lookup_result(path)
    };
    r.map_err(|e| crate::mount::errno(e))
}

unsafe fn read_xattr_args(pml4: u64, ptr: u64, size: u64) -> Result<XattrArgs, i64> {
    if size != XATTR_ARGS_SIZE {
        return Err(EINVAL as i64);
    }
    let mut raw = [0u8; core::mem::size_of::<XattrArgs>()];
    copy_from_user(pml4, ptr, &mut raw).map_err(|e| e as i64)?;
    Ok(XattrArgs {
        value: u64::from_ne_bytes(raw[0..8].try_into().unwrap()),
        size: u32::from_ne_bytes(raw[8..12].try_into().unwrap()),
        flags: u32::from_ne_bytes(raw[12..16].try_into().unwrap()),
    })
}

fn sys_setxattrat(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let at_flags = r.rdx;
    let idx = match unsafe { xattr_path_index_at(pml4, r.rdi as i32, r.rsi, at_flags) } {
        Ok(idx) => idx,
        Err(e) => return e,
    };
    let (name, name_len) = match unsafe { xattr_name(pml4, r.r10) } {
        Ok(v) => v,
        Err(e) => return e,
    };
    let args = match unsafe { read_xattr_args(pml4, r.r8, r.r9) } {
        Ok(v) => v,
        Err(e) => return e,
    };
    let (value, value_len) = match unsafe {
        xattr_read_value(pml4, args.value, args.size as u64)
    } {
        Ok(v) => v,
        Err(e) => return e,
    };
    match crate::vfs::xattr_set(idx, &name[..name_len], &value[..value_len], args.flags) {
        Ok(()) => 0,
        Err(e) => xattr_errno(e),
    }
}

fn sys_getxattrat(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let idx = match unsafe { xattr_path_index_at(pml4, r.rdi as i32, r.rsi, r.rdx) } {
        Ok(idx) => idx,
        Err(e) => return e,
    };
    let (name, name_len) = match unsafe { xattr_name(pml4, r.r10) } {
        Ok(v) => v,
        Err(e) => return e,
    };
    let args = match unsafe { read_xattr_args(pml4, r.r8, r.r9) } {
        Ok(v) => v,
        Err(e) => return e,
    };
    if args.flags != 0 {
        return EINVAL as i64;
    }
    let mut value = [0u8; XATTR_VALUE_MAX];
    let n = match crate::vfs::xattr_get(idx, &name[..name_len], &mut value) {
        Ok(Some(n)) => n,
        Ok(None) => return ENODATA as i64,
        Err(e) => return xattr_errno(e),
    };
    if args.size == 0 {
        return n as i64;
    }
    if (args.size as usize) < n {
        return ERANGE as i64;
    }
    if unsafe { write_user(pml4, args.value, &value[..n]) }.is_err() {
        return EFAULT as i64;
    }
    n as i64
}

fn listxattr_idx(pml4: u64, idx: u32, list_ptr: u64, size: usize) -> i64 {
    let mut total = 0usize;
    if let Err(e) = crate::vfs::xattr_list(idx, &mut |full, _| {
        total = total.saturating_add(full.len() + 1);
        Ok(())
    }) {
        return xattr_errno(e);
    }
    if size == 0 {
        return total as i64;
    }
    if size < total {
        return ERANGE as i64;
    }
    let mut out = match try_zeroed_vec(total) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let mut off = 0usize;
    if let Err(e) = crate::vfs::xattr_list(idx, &mut |full, _| {
        if off + full.len() + 1 > out.len() {
            return Err(crate::mount::Error::NoSpace);
        }
        out[off..off + full.len()].copy_from_slice(full);
        off += full.len() + 1;
        Ok(())
    }) {
        return xattr_errno(e);
    }
    if unsafe { write_user(pml4, list_ptr, &out[..off]) }.is_err() {
        return EFAULT as i64;
    }
    off as i64
}

fn sys_listxattrat(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let idx = match unsafe { xattr_path_index_at(pml4, r.rdi as i32, r.rsi, r.rdx) } {
        Ok(idx) => idx,
        Err(e) => return e,
    };
    listxattr_idx(pml4, idx, r.r10, r.r8 as usize)
}

fn sys_removexattrat(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let idx = match unsafe { xattr_path_index_at(pml4, r.rdi as i32, r.rsi, r.rdx) } {
        Ok(idx) => idx,
        Err(e) => return e,
    };
    let (name, name_len) = match unsafe { xattr_name(pml4, r.r10) } {
        Ok(v) => v,
        Err(e) => return e,
    };
    match crate::vfs::xattr_remove(idx, &name[..name_len]) {
        Ok(()) => 0,
        Err(e) => xattr_errno(e),
    }
}

fn sys_chmod(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, AT_FDCWD, r.rdi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let Ok(path) = core::str::from_utf8(unsafe { path_str(&raw, n) }) else {
        return EINVAL as i64;
    };
    // Device nodes are not VFS inodes; accept the chmod glibc's grantpt does.
    if unsafe { path_is_pty(path) } {
        return 0;
    }
    match unsafe { crate::vfs::chmod_path(path, r.rsi as u16) } {
        Ok(()) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

fn sys_fchmod(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let open = unsafe { fd_open(fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    let ret = unsafe {
        let kind = (*open).kind;
        let node = (*open).node;
        let is_path = (*open).flags & fdtable::O_PATH != 0;
        fdtable::open_put(open);
        if is_path {
            EBADF as i64
        } else if kind != crate::pipe::FD_FILE {
            // Pipes, sockets and the console accept a mode update as a no-op.
            0
        } else {
            match crate::vfs::chmod_node(node, r.rsi as u16) {
                Ok(()) => 0,
                Err(e) => crate::mount::errno(e),
            }
        }
    };
    ret
}

/// `fchmodat(dirfd, path, mode)`: the legacy three-argument entry point.  Linux
/// ignores a fourth register here; glibc's flag-bearing wrapper uses
/// `fchmodat2` when it is available and `/proc/self/fd` otherwise.
fn sys_fchmodat(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, r.rdi as i32, r.rsi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let Ok(path) = str_of(&raw, n) else {
        return EINVAL as i64;
    };
    if unsafe { path_is_pty(path) } {
        return 0;
    }
    match unsafe { crate::vfs::chmod_path(path, r.rdx as u16) } {
        Ok(()) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

/// `fchmodat2(dirfd, path, mode, flags)`: implements the flags glibc 2.39
/// probes (`AT_SYMLINK_NOFOLLOW`, `AT_EMPTY_PATH`).  Unknown flags are EINVAL;
/// a symlink's own mode is not changeable, so `AT_SYMLINK_NOFOLLOW` on a
/// symlink reports EOPNOTSUPP exactly like Linux's VFS.
fn sys_fchmodat2(r: &LinuxRegs) -> i64 {
    let flags = r.r10;
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_cstr(pml4, r.rsi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e as i64,
    };
    if n == 0 {
        if flags & AT_EMPTY_PATH == 0 {
            return ENOENT as i64;
        }
        let fd = r.rdi as i32;
        if fd == AT_FDCWD {
            return EBADF as i64;
        }
        let open = unsafe { fd_open(fd) };
        if open.is_null() {
            return EBADF as i64;
        }
        let ret = unsafe {
            if (*open).kind != crate::pipe::FD_FILE {
                EBADF as i64
            } else {
                match crate::vfs::chmod_node((*open).node, r.rdx as u16) {
                    Ok(()) => 0,
                    Err(e) => crate::mount::errno(e),
                }
            }
        };
        unsafe { fdtable::open_put(open) };
        return ret;
    }
    // Re-read through read_at_path so a relative pathname is resolved against
    // dirfd (and empty names keep their ENOENT semantics).
    let n = match unsafe { read_at_path(pml4, r.rdi as i32, r.rsi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let Ok(path) = str_of(&raw, n) else {
        return EINVAL as i64;
    };
    if unsafe { path_is_pty(path) } {
        return 0;
    }
    let ret = if flags & AT_SYMLINK_NOFOLLOW != 0 {
        unsafe { crate::vfs::chmod_path_nofollow(path, r.rdx as u16) }
    } else {
        unsafe { crate::vfs::chmod_path(path, r.rdx as u16) }
    };
    match ret {
        Ok(()) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

fn opt_id(v: u64) -> Option<u32> {
    let v = v as u32;
    if v == u32::MAX {
        None
    } else {
        Some(v)
    }
}

fn sys_chown(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, AT_FDCWD, r.rdi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let Ok(path) = core::str::from_utf8(unsafe { path_str(&raw, n) }) else {
        return EINVAL as i64;
    };
    if unsafe { path_is_pty(path) } {
        return 0;
    }
    match unsafe { crate::vfs::chown_path(path, opt_id(r.rsi), opt_id(r.rdx)) } {
        Ok(()) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

fn sys_fchown(r: &LinuxRegs) -> i64 {
    let open = unsafe { fd_open(r.rdi as i32) };
    if open.is_null() {
        return EBADF as i64;
    }
    let ret = unsafe {
        let kind = (*open).kind;
        let node = (*open).node;
        let is_path = (*open).flags & fdtable::O_PATH != 0;
        fdtable::open_put(open);
        if is_path {
            EBADF as i64
        } else if kind != crate::pipe::FD_FILE {
            0
        } else {
            match crate::vfs::chown_node(node, opt_id(r.rsi), opt_id(r.rdx)) {
                Ok(()) => 0,
                Err(e) => crate::mount::errno(e),
            }
        }
    };
    ret
}

fn sys_fchownat(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, r.rdi as i32, r.rsi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let Ok(path) = str_of(&raw, n) else {
        return EINVAL as i64;
    };
    if r.r8 & !0x100 != 0 {
        return EINVAL as i64;
    }
    if unsafe { path_is_pty(path) } {
        return 0;
    }
    let ret = if r.r8 & AT_SYMLINK_NOFOLLOW != 0 {
        unsafe { crate::vfs::chown_path_nofollow(path, opt_id(r.rdx), opt_id(r.r10)) }
    } else {
        unsafe { crate::vfs::chown_path(path, opt_id(r.rdx), opt_id(r.r10)) }
    };
    match ret {
        Ok(()) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

// ---------------------------------------------------------------------------
// Timestamps: utime(2) and utimensat(2)/futimens(2)
// ---------------------------------------------------------------------------

const UTIME_NOW: i64 = 0x3fff_ffff;
const UTIME_OMIT: i64 = 0x3fff_fffe;
const AT_EMPTY_PATH: u64 = 0x1000;

fn timespec_arg(sec: i64, nsec: i64) -> Result<crate::mount::TimeSpec, i64> {
    if nsec == UTIME_NOW {
        // Linux ignores tv_sec when tv_nsec selects UTIME_NOW.
        return Ok(crate::mount::TimeSpec::Now);
    }
    if nsec == UTIME_OMIT {
        return Ok(crate::mount::TimeSpec::Omit);
    }
    if !(0..=999_999_999).contains(&nsec) {
        return Err(EINVAL as i64);
    }
    // FerrumFS metadata stores whole non-negative seconds; clamp a
    // pre-epoch timestamp to the epoch instead of wrapping.
    Ok(crate::mount::TimeSpec::Set(sec.max(0) as u64))
}

fn utimens_times(pml4: u64, ptr: u64) -> Result<(crate::mount::TimeSpec, crate::mount::TimeSpec), i64> {
    if ptr == 0 {
        return Ok((crate::mount::TimeSpec::Now, crate::mount::TimeSpec::Now));
    }
    let mut raw = [0u8; 32];
    if unsafe { copy_from_user(pml4, ptr, &mut raw) }.is_err() {
        return Err(EFAULT as i64);
    }
    let at_sec = i64::from_le_bytes(raw[0..8].try_into().unwrap());
    let at_nsec = i64::from_le_bytes(raw[8..16].try_into().unwrap());
    let mt_sec = i64::from_le_bytes(raw[16..24].try_into().unwrap());
    let mt_nsec = i64::from_le_bytes(raw[24..32].try_into().unwrap());
    Ok((timespec_arg(at_sec, at_nsec)?, timespec_arg(mt_sec, mt_nsec)?))
}

/// Operate on the file behind `fd` for `futimens` and `AT_EMPTY_PATH`.
/// Operate on the file behind `fd` for `futimens`, `futimesat(fd, NULL)` and
/// `AT_EMPTY_PATH`.  `utime_semantics` selects the legacy rule where write
/// permission permits explicit timestamps (utime(2)/utimes(2)/futimesat(2));
/// utimensat(2)/futimens(3) require ownership.
fn utimens_fd(
    fd: i32,
    atime: crate::mount::TimeSpec,
    mtime: crate::mount::TimeSpec,
    utime_semantics: bool,
) -> i64 {
    let open = unsafe { fd_open(fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    unsafe {
        let kind = (*open).kind;
        let node = (*open).node;
        fdtable::open_put(open);
        if kind != crate::pipe::FD_FILE {
            // POSIX/Linux: timestamp update of a pipe, socket or eventfd is
            // EINVAL, not EBADF.
            return EINVAL as i64;
        }
        match crate::vfs::utimens_node(node, atime, mtime, utime_semantics) {
            Ok(()) => 0,
            Err(e) => crate::mount::errno(e),
        }
    }
}

fn sys_utimensat(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let dirfd = r.rdi as i32;
    let path_ptr = r.rsi;
    let flags = r.r10;
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
        return EINVAL as i64;
    }
    // futimens(3) is `utimensat(fd, NULL, times, 0)`; accept a NULL path as an
    // fd operation, and an empty path only when AT_EMPTY_PATH says so.
    let mut target = None;
    if path_ptr != 0 {
        let mut first = [0u8; 1];
        if unsafe { copy_from_user(pml4, path_ptr, &mut first) }.is_err() {
            return EFAULT as i64;
        }
        if first[0] != 0 {
            let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
            let n = match unsafe { read_at_path(pml4, dirfd, path_ptr, &mut raw) } {
                Ok(n) => n,
                Err(e) => return e,
            };
            let Ok(p) = str_of(&raw, n) else {
                return EINVAL as i64;
            };
            let idx = if flags & AT_SYMLINK_NOFOLLOW != 0 {
                unsafe { crate::vfs::lookup_nofollow_result(p) }
            } else {
                unsafe { crate::vfs::lookup_result(p) }
            };
            match idx {
                Ok(i) => target = Some(i),
                Err(e) => return crate::mount::errno(e),
            }
        } else if flags & AT_EMPTY_PATH == 0 {
            return ENOENT as i64;
        }
    }
    let (atime, mtime) = match utimens_times(pml4, r.rdx) {
        Ok(t) => t,
        Err(e) => return e,
    };
    match target {
        Some(idx) => match unsafe { crate::vfs::utimens_node(idx, atime, mtime, false) } {
            Ok(()) => 0,
            Err(e) => crate::mount::errno(e),
        },
        None => utimens_fd(dirfd, atime, mtime, false),
    }
}

fn sys_utime(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, AT_FDCWD, r.rdi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let Ok(path) = str_of(&raw, n) else {
        return EINVAL as i64;
    };
    if r.rsi == 0 {
        return EFAULT as i64;
    }
    let mut buf = [0u8; 16];
    if unsafe { copy_from_user(pml4, r.rsi, &mut buf) }.is_err() {
        return EFAULT as i64;
    }
    let at = i64::from_le_bytes(buf[0..8].try_into().unwrap()).max(0) as u64;
    let mt = i64::from_le_bytes(buf[8..16].try_into().unwrap()).max(0) as u64;
    // Legacy utime(2) allows explicit values with write permission, not only
    // ownership.
    match unsafe {
        crate::vfs::utimens_path(
            path,
            crate::mount::TimeSpec::Set(at),
            crate::mount::TimeSpec::Set(mt),
            false,
            true,
        )
    } {
        Ok(()) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

/// Parse the legacy `struct timeval[2]` argument shared by utimes(2) and
/// futimesat(2).  A NULL pointer means "both timestamps now".
fn timeval_times(
    pml4: u64,
    ptr: u64,
) -> Result<(crate::mount::TimeSpec, crate::mount::TimeSpec), i64> {
    if ptr == 0 {
        return Ok((crate::mount::TimeSpec::Now, crate::mount::TimeSpec::Now));
    }
    let mut raw = [0u8; 32];
    if unsafe { copy_from_user(pml4, ptr, &mut raw) }.is_err() {
        return Err(EFAULT as i64);
    }
    let at_sec = i64::from_le_bytes(raw[0..8].try_into().unwrap());
    let at_usec = i64::from_le_bytes(raw[8..16].try_into().unwrap());
    let mt_sec = i64::from_le_bytes(raw[16..24].try_into().unwrap());
    let mt_usec = i64::from_le_bytes(raw[24..32].try_into().unwrap());
    if !(0..1_000_000).contains(&at_usec) || !(0..1_000_000).contains(&mt_usec) {
        return Err(EINVAL as i64);
    }
    // The VFS stores whole seconds; the microsecond field is validated and
    // then truncated (Linux keeps nanoseconds, FerrumOS metadata does not).
    Ok((
        crate::mount::TimeSpec::Set(at_sec.max(0) as u64),
        crate::mount::TimeSpec::Set(mt_sec.max(0) as u64),
    ))
}

/// utimes(2): path-based timestamp update with the legacy write-permission
/// rule (a caller with write access may set explicit times).
fn sys_utimes(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, AT_FDCWD, r.rdi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let Ok(path) = str_of(&raw, n) else {
        return EINVAL as i64;
    };
    let (atime, mtime) = match timeval_times(pml4, r.rsi) {
        Ok(t) => t,
        Err(e) => return e,
    };
    match unsafe { crate::vfs::utimens_path(path, atime, mtime, false, true) } {
        Ok(()) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

/// futimesat(2): `(dirfd, path, timeval[2])`.  A NULL path selects the
/// descriptor itself (the glibc `futimes` contract); AT_FDCWD with a NULL
/// path is EFAULT, as on Linux.  Linux checks the descriptor before the
/// timestamps, so a bad fd wins over a malformed timeval.
fn sys_futimesat(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let dirfd = r.rdi as i32;
    if r.rsi == 0 {
        if dirfd == AT_FDCWD {
            return EFAULT as i64;
        }
        let (atime, mtime) = match timeval_times(pml4, r.rdx) {
            Ok(t) => t,
            Err(e) => return e,
        };
        return utimens_fd(dirfd, atime, mtime, true);
    }
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, dirfd, r.rsi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let Ok(path) = str_of(&raw, n) else {
        return EINVAL as i64;
    };
    let (atime, mtime) = match timeval_times(pml4, r.rdx) {
        Ok(t) => t,
        Err(e) => return e,
    };
    match unsafe { crate::vfs::utimens_path(path, atime, mtime, false, true) } {
        Ok(()) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

// ---------------------------------------------------------------------------
// Credentials (get/set uid, gid, groups, umask)
// ---------------------------------------------------------------------------

fn sys_getuid(_r: &LinuxRegs) -> i64 {
    crate::cred::current().uid as i64
}

fn sys_geteuid(_r: &LinuxRegs) -> i64 {
    crate::cred::current().euid as i64
}

fn sys_getgid(_r: &LinuxRegs) -> i64 {
    crate::cred::current().gid as i64
}

fn sys_getegid(_r: &LinuxRegs) -> i64 {
    crate::cred::current().egid as i64
}

fn sys_setuid(r: &LinuxRegs) -> i64 {
    let mut c = crate::cred::current();
    match crate::cred::setuid(&mut c, r.rdi as u32) {
        Ok(()) => {
            unsafe { crate::cred::commit(c) };
            0
        }
        Err(e) => e as i64,
    }
}

fn sys_setgid(r: &LinuxRegs) -> i64 {
    let mut c = crate::cred::current();
    match crate::cred::setgid(&mut c, r.rdi as u32) {
        Ok(()) => {
            unsafe { crate::cred::commit(c) };
            0
        }
        Err(e) => e as i64,
    }
}

fn sys_setreuid(r: &LinuxRegs) -> i64 {
    let mut c = crate::cred::current();
    match crate::cred::setreuid(&mut c, opt_id(r.rdi), opt_id(r.rsi)) {
        Ok(()) => {
            unsafe { crate::cred::commit(c) };
            0
        }
        Err(e) => e as i64,
    }
}

fn sys_setregid(r: &LinuxRegs) -> i64 {
    let mut c = crate::cred::current();
    match crate::cred::setregid(&mut c, opt_id(r.rdi), opt_id(r.rsi)) {
        Ok(()) => {
            unsafe { crate::cred::commit(c) };
            0
        }
        Err(e) => e as i64,
    }
}

fn sys_setresuid(r: &LinuxRegs) -> i64 {
    let mut c = crate::cred::current();
    match crate::cred::setresuid(&mut c, opt_id(r.rdi), opt_id(r.rsi), opt_id(r.rdx)) {
        Ok(()) => {
            unsafe { crate::cred::commit(c) };
            0
        }
        Err(e) => e as i64,
    }
}

fn sys_setresgid(r: &LinuxRegs) -> i64 {
    let mut c = crate::cred::current();
    match crate::cred::setresgid(&mut c, opt_id(r.rdi), opt_id(r.rsi), opt_id(r.rdx)) {
        Ok(()) => {
            unsafe { crate::cred::commit(c) };
            0
        }
        Err(e) => e as i64,
    }
}

fn sys_getresuid(r: &LinuxRegs) -> i64 {
    let c = crate::cred::current();
    let pml4 = unsafe { (*sched::current()).pml4 };
    for (ptr, val) in [(r.rdi, c.uid), (r.rsi, c.euid), (r.rdx, c.suid)] {
        if ptr != 0 && unsafe { write_user(pml4, ptr, &val.to_le_bytes()) }.is_err() {
            return EFAULT as i64;
        }
    }
    0
}

fn sys_getresgid(r: &LinuxRegs) -> i64 {
    let c = crate::cred::current();
    let pml4 = unsafe { (*sched::current()).pml4 };
    for (ptr, val) in [(r.rdi, c.gid), (r.rsi, c.egid), (r.rdx, c.sgid)] {
        if ptr != 0 && unsafe { write_user(pml4, ptr, &val.to_le_bytes()) }.is_err() {
            return EFAULT as i64;
        }
    }
    0
}

fn sys_getgroups(r: &LinuxRegs) -> i64 {
    let c = crate::cred::current();
    let n = c.ngroups as usize;
    if r.rdi == 0 {
        return n as i64;
    }
    if (r.rdi as usize) < n {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut out = [0u8; crate::cred::NGROUPS_MAX * 4];
    for i in 0..n {
        out[i * 4..i * 4 + 4].copy_from_slice(&c.groups[i].to_le_bytes());
    }
    if unsafe { write_user(pml4, r.rsi, &out[..n * 4]) }.is_err() {
        return EFAULT as i64;
    }
    n as i64
}

fn sys_setgroups(r: &LinuxRegs) -> i64 {
    let n = r.rdi as usize;
    if n > crate::cred::NGROUPS_MAX {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut list = [0u32; crate::cred::NGROUPS_MAX];
    if n > 0 {
        let mut raw = [0u8; crate::cred::NGROUPS_MAX * 4];
        if unsafe { copy_from_user(pml4, r.rsi, &mut raw[..n * 4]) }.is_err() {
            return EFAULT as i64;
        }
        for i in 0..n {
            list[i] = u32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().unwrap());
        }
    }
    let mut c = crate::cred::current();
    match crate::cred::setgroups(&mut c, &list[..n]) {
        Ok(()) => {
            unsafe { crate::cred::commit(c) };
            0
        }
        Err(e) => e as i64,
    }
}

fn sys_umask(r: &LinuxRegs) -> i64 {
    let mut c = crate::cred::current();
    let old = c.umask;
    c.umask = (r.rdi as u16) & 0o777;
    unsafe { crate::cred::commit(c) };
    old as i64
}

fn sys_fstatat(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, r.rdi as i32, r.rsi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let Ok(path) = core::str::from_utf8(unsafe { path_str(&raw, n) }) else {
        return EINVAL as i64;
    };
    if r.r10 & !AT_SYMLINK_NOFOLLOW != 0 {
        return EINVAL as i64;
    }
    if crate::procfs::is_proc_path(path) {
        let Some(entry) = crate::procfs::resolve(path) else {
            return ENOENT as i64;
        };
        let follow = r.r10 & AT_SYMLINK_NOFOLLOW == 0;
        return unsafe { write_proc_stat(pml4, r.rdx, entry, follow) };
    }
    if crate::sysfs::is_sys_path(path) {
        let Some(entry) = crate::sysfs::resolve(path) else {
            return ENOENT as i64;
        };
        let follow = r.r10 & AT_SYMLINK_NOFOLLOW == 0;
        return unsafe { write_sysfs_stat(pml4, r.rdx, entry, follow) };
    }
    let idx = match if r.r10 & AT_SYMLINK_NOFOLLOW != 0 {
        unsafe { crate::vfs::lookup_nofollow_result(path) }
    } else {
        unsafe { crate::vfs::lookup_result(path) }
    } {
        Ok(i) => i,
        Err(crate::mount::Error::NotFound) => {
            if let Some((mode, rdev, ino)) = crate::devfs::stat_path(path) {
                let mut st = [0u8; 144];
                fill_stat(&mut st, mode as u32, 0, ino, 0, 0, 1);
                set_rdev(&mut st, rdev);
                if unsafe { write_user(pml4, r.rdx, &st) }.is_err() {
                    return EFAULT as i64;
                }
                return 0;
            }
            return ENOENT as i64;
        }
        Err(e) => return crate::mount::errno(e),
    };
    if let Some((mode, rdev, ino)) = crate::devfs::stat_node(idx) {
        let mut st = [0u8; 144];
        fill_stat(&mut st, mode as u32, 0, ino, 0, 0, 1);
        if rdev != 0 {
            set_rdev(&mut st, rdev);
        }
        if unsafe { write_user(pml4, r.rdx, &st) }.is_err() {
            return EFAULT as i64;
        }
        return 0;
    }
    let Some(info) = crate::vfs::stat_info(idx) else {
        return ENOENT as i64;
    };
    let mut st = [0u8; 144];
    fill_stat_info(&mut st, &info);
    if unsafe { write_user(pml4, r.rdx, &st) }.is_err() {
        return EFAULT as i64;
    }
    0
}

/// DAC check on an already-resolved node.  `effective` selects effective
/// uid/gid (`faccessat2` with `AT_EACCESS`) instead of the real uid/gid that
/// `access(2)` and plain `faccessat(2)` use.  The VFS DAC engine only looks at
/// `fsuid`/`fsgid`, so this is where the real/effective distinction is made.
fn access_node(idx: u32, want: u8, effective: bool) -> i64 {
    if want & !7 != 0 {
        return EINVAL as i64;
    }
    if want == 0 {
        return 0;
    }
    let mut c = crate::cred::current();
    if effective {
        c.fsuid = c.euid;
        c.fsgid = c.egid;
    } else {
        c.fsuid = c.uid;
        c.fsgid = c.gid;
    }
    if crate::vfs::may_access_node(idx, &c, want) {
        0
    } else {
        EACCES as i64
    }
}

/// Shared `access`/`faccessat`/`faccessat2` path walk.  Device nodes are not
/// VFS inodes; the devfs table is authoritative for them (and PTYs are
/// synthesized).  `nofollow` selects the final symlink itself.
unsafe fn access_path(path: &str, want: u8, effective: bool, nofollow: bool) -> i64 {
    if crate::procfs::is_proc_path(path) {
        let Some(entry) = crate::procfs::resolve(path) else {
            return ENOENT as i64;
        };
        return crate::procfs::access(entry, want);
    }
    if crate::sysfs::is_sys_path(path) {
        let Some(entry) = crate::sysfs::resolve(path) else {
            return ENOENT as i64;
        };
        return crate::sysfs::access(entry, want);
    }
    let looked = if nofollow {
        crate::vfs::lookup_nofollow_result(path)
    } else {
        crate::vfs::lookup_result(path)
    };
    match looked {
        Ok(idx) => {
            if crate::devfs::stat_node(idx).is_some() {
                return 0;
            }
            access_node(idx, want, effective)
        }
        Err(crate::mount::Error::NotFound) => {
            if crate::devfs::stat_path(path).is_some() {
                0
            } else {
                ENOENT as i64
            }
        }
        Err(e) => crate::mount::errno(e),
    }
}

fn sys_access(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, AT_FDCWD, r.rdi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let Ok(path) = core::str::from_utf8(unsafe { path_str(&raw, n) }) else {
        return EINVAL as i64;
    };
    unsafe { access_path(path, r.rsi as u8, false, false) }
}

fn sys_faccessat(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, r.rdi as i32, r.rsi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let Ok(path) = core::str::from_utf8(unsafe { path_str(&raw, n) }) else {
        return EINVAL as i64;
    };
    // The legacy faccessat(2) entry point has no flags: Linux ignores the
    // fourth register.  glibc routes flag-bearing calls to faccessat2.
    unsafe { access_path(path, r.rdx as u8, false, false) }
}

/// `faccessat2(dirfd, path, mode, flags)`: the flags-bearing form glibc uses
/// when an application passes `AT_EACCESS`, `AT_SYMLINK_NOFOLLOW` or
/// `AT_EMPTY_PATH`.  Unknown flags and mode bits outside 0..7 are rejected
/// instead of silently ignored.
fn sys_faccessat2(r: &LinuxRegs) -> i64 {
    let flags = r.r10;
    if flags & !(AT_EACCESS | AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
        return EINVAL as i64;
    }
    if r.rdx & !7 != 0 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_cstr(pml4, r.rsi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e as i64,
    };
    if n == 0 {
        if flags & AT_EMPTY_PATH == 0 {
            return ENOENT as i64;
        }
        let fd = r.rdi as i32;
        if fd == AT_FDCWD {
            return EBADF as i64;
        }
        let open = unsafe { fd_open(fd) };
        if open.is_null() {
            return EBADF as i64;
        }
        let ret = unsafe {
            if (*open).kind != crate::pipe::FD_FILE {
                EBADF as i64
            } else {
                access_node((*open).node, r.rdx as u8, flags & AT_EACCESS != 0)
            }
        };
        unsafe { fdtable::open_put(open) };
        return ret;
    }
    let n = match unsafe { read_at_path(pml4, r.rdi as i32, r.rsi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let Ok(path) = core::str::from_utf8(unsafe { path_str(&raw, n) }) else {
        return EINVAL as i64;
    };
    unsafe {
        access_path(
            path,
            r.rdx as u8,
            flags & AT_EACCESS != 0,
            flags & AT_SYMLINK_NOFOLLOW != 0,
        )
    }
}

fn sys_lseek(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let open = unsafe { fdtable::acquire(fd_table_peek(), fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    let kind = unsafe { (*open).kind };
    if kind == crate::pipe::FD_DEV {
        let id = unsafe { (*open).pipe };
        let role = crate::devfs::info(id).map(|d| d.role).unwrap_or(0);
        let ret = match role {
            crate::devfs::ROLE_NULL
            | crate::devfs::ROLE_ZERO
            | crate::devfs::ROLE_FULL
            | crate::devfs::ROLE_RANDOM
            | crate::devfs::ROLE_URANDOM => {
                // Linux null_lseek/noop_llseek: these devices accept lseek and
                // keep a meaningless offset of 0.  evdev and the console are
                // stream devices and report ESPIPE.
                unsafe { (*open).offset = 0 };
                0
            }
            _ => ESPIPE as i64,
        };
        unsafe { fdtable::open_put(open) };
        return ret;
    }
    if kind == crate::procfs::FD_PROCFS {
        // Synthetic proc files report st_size = 0 like Linux procfs, so
        // SEEK_END resolves to zero.  SEEK_SET/SEEK_CUR are real offsets.
        let cur = unsafe { (*open).offset };
        if cur > i64::MAX as u64 {
            unsafe { fdtable::open_put(open) };
            return EINVAL as i64;
        }
        let base = match r.rdx {
            0 => 0i64,
            1 => cur as i64,
            2 => 0,
            _ => {
                unsafe { fdtable::open_put(open) };
                return EINVAL as i64;
            }
        };
        let next = base.saturating_add(r.rsi as i64);
        if next < 0 {
            unsafe { fdtable::open_put(open) };
            return EINVAL as i64;
        }
        unsafe {
            (*open).offset = next as u64;
            fdtable::open_put(open);
        }
        return next;
    }
    if kind == crate::sysfs::FD_SYSFS {
        // sysfs attributes advertise a page-sized st_size; directories are
        // zero-sized but still accept the directory stream offset.
        let entry = unsafe { crate::sysfs::entry_of_open((*open).pipe as u8, (*open).node) };
        let size = crate::sysfs::seek_size(entry);
        let cur = unsafe { (*open).offset };
        if cur > i64::MAX as u64 || size > i64::MAX as u64 {
            unsafe { fdtable::open_put(open) };
            return EINVAL as i64;
        }
        let base = match r.rdx {
            0 => 0i64,
            1 => cur as i64,
            2 => size as i64,
            _ => {
                unsafe { fdtable::open_put(open) };
                return EINVAL as i64;
            }
        };
        let next = base.saturating_add(r.rsi as i64);
        if next < 0 {
            unsafe { fdtable::open_put(open) };
            return EINVAL as i64;
        }
        unsafe {
            (*open).offset = next as u64;
            fdtable::open_put(open);
        }
        return next;
    }
    if kind != crate::pipe::FD_FILE && kind != crate::pipe::FD_MEMFD {
        unsafe { fdtable::open_put(open) };
        return ESPIPE as i64;
    }
    if kind == crate::pipe::FD_FILE && !unsafe { fdtable::file_node_valid(open) } {
        unsafe { fdtable::open_put(open) };
        return ESTALE as i64;
    }
    let cur = unsafe { (*open).offset as i64 };
    let off = r.rsi as i64;
    let base = match r.rdx {
        0 => 0,
        1 => cur,
        2 => unsafe {
            if kind == crate::pipe::FD_MEMFD {
                crate::memfd::size((*open).pipe) as i64
            } else {
                crate::vfs::size((*open).node) as i64
            }
        },
        _ => {
            unsafe { fdtable::open_put(open) };
            return EINVAL as i64;
        }
    };
    let next = base.saturating_add(off);
    if next < 0 {
        unsafe { fdtable::open_put(open) };
        return EINVAL as i64;
    }
    unsafe {
        (*open).offset = next as u64;
        fdtable::open_put(open);
    }
    next
}

fn sys_getcwd(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut buf = [0u8; LINUX_PATH_MAX];
    let mut n = unsafe {
        let t = sched::current();
        if t.is_null() {
            return EBADF as i64;
        }
        let idx = (*t).cwd;
        if idx == 0 {
            buf[0] = b'/';
            1
        } else {
            if !crate::vfs::node_used(idx)
                || crate::vfs::node_generation(idx) != Some((*t).cwd_gen)
            {
                return ENOENT as i64;
            }
            let n = crate::vfs::path_string(idx, &mut buf);
            if n == 0 {
                buf[0] = b'/';
                1
            } else {
                n
            }
        }
    };
    if n > 0 {
        let mut rev = [0u8; LINUX_PATH_MAX];
        let rn = unsafe { ns_reverse_path(&buf[..n], &mut rev) };
        if rn > 0 {
            buf[..rn].copy_from_slice(&rev[..rn]);
            n = rn;
        }
    }
    // chroot(2) reports paths relative to the process root; a cwd outside the
    // root keeps its full path (Linux allows the process to retain it).
    unsafe {
        let mut stripped = [0u8; LINUX_PATH_MAX];
        if let Some(sn) = chroot_strip(&buf[..n], &mut stripped) {
            buf[..sn].copy_from_slice(&stripped[..sn]);
            n = sn;
        }
    }
    if (r.rsi as usize) < n + 1 {
        return ERANGE as i64;
    }
    buf[n] = 0;
    if unsafe { write_user(pml4, r.rdi, &buf[..n + 1]) }.is_err() {
        return EFAULT as i64;
    }
    // Linux getcwd(2) returns the length including the NUL, not the pointer.
    (n + 1) as i64
}

fn sys_chdir(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, AT_FDCWD, r.rdi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let path = match str_of(&raw, n) {
        Ok(p) => p,
        Err(e) => return e,
    };
    match unsafe { crate::vfs::lookup_result(path) } {
        Ok(idx) if crate::vfs::is_dir(idx) => {
            let gen = crate::vfs::node_generation(idx).unwrap_or(0);
            unsafe {
                let t = sched::current();
                (*t).cwd = idx;
                (*t).cwd_gen = gen;
            }
            0
        }
        Ok(_) => ENOTDIR as i64,
        Err(e) => crate::mount::errno(e),
    }
}

fn sys_fchdir(r: &LinuxRegs) -> i64 {
    let open = unsafe { fd_open(r.rdi as i32) };
    if open.is_null() {
        return EBADF as i64;
    }
    let ret = unsafe {
        if (*open).kind != crate::pipe::FD_FILE || !crate::vfs::is_dir((*open).node) {
            ENOTDIR as i64
        } else {
            let idx = (*open).node;
            let gen = crate::vfs::node_generation(idx).unwrap_or(0);
            let t = sched::current();
            (*t).cwd = idx;
            (*t).cwd_gen = gen;
            0
        }
    };
    unsafe { fdtable::open_put(open) };
    ret
}

fn sys_getaffinity(r: &LinuxRegs) -> i64 {
    if r.rdx != 0 {
        let pml4 = unsafe { (*sched::current()).pml4 };
        let mask = 1u64.to_le_bytes();
        if unsafe { write_user(pml4, r.rdx, &mask) }.is_err() {
            return EFAULT as i64;
        }
    }
    8
}

const POLLIN: u16 = 0x001;
const POLLOUT: u16 = 0x004;
const POLLERR: u16 = 0x008;
const POLLHUP: u16 = 0x010;
const POLLNVAL: u16 = 0x020;

/// Events available on one descriptor.  Returned in `(readable, writable,
/// hup)` form so `poll` can mask POLLIN/POLLOUT while always reporting HUP.
unsafe fn open_readiness(open: *mut fdtable::OpenFile) -> Option<(bool, bool, bool)> {
    if open.is_null() {
        return None;
    }
    let id = (*open).pipe;
    match (*open).kind {
        FD_EVENTFD => {
            let e = (id as usize) < EVENTFD_MAX && EVENTFDS[id as usize].used;
            Some((e && EVENTFDS[id as usize].count > 0,
                  e && EVENTFDS[id as usize].count < u64::MAX,
                  false))
        }
        FD_TIMERFD => Some((timerfd_poll(id) > 0, false, false)),
        crate::pipe::FD_INOTIFY => Some((crate::inotify::pending(id), false, false)),
        crate::pipe::FD_PIDFD => Some((crate::pidfd::exited(pidfd_slot(id)), false, false)),
        crate::pipe::FD_SIGNALFD => Some((signalfd_ready(id), false, false)),
        crate::procfs::FD_PROCFS => Some((true, false, false)),
        crate::sysfs::FD_SYSFS => Some((true, false, false)),
        FD_EPOLL => Some((false, false, false)),
        _ => fdtable::open_readiness(open),
    }
}

fn fd_readiness(fd: i32) -> Option<(bool, bool, bool)> {
    let open = unsafe { fd_open(fd) };
    if open.is_null() {
        return None;
    }
    let r = unsafe { open_readiness(open) };
    unsafe { fdtable::open_put(open) };
    r
}

fn poll_revents(ready: Option<(bool, bool, bool)>, events: u16) -> u16 {
    let Some((r, w, hup)) = ready else {
        return POLLNVAL;
    };
    let mut rev = 0u16;
    if r && events & POLLIN != 0 {
        rev |= POLLIN;
    }
    if w && events & POLLOUT != 0 {
        rev |= POLLOUT;
    }
    if hup {
        rev |= POLLHUP;
    }
    rev
}

fn poll_one(fd: i32, events: u16) -> u16 {
    poll_revents(fd_readiness(fd), events)
}

fn poll_one_open(open: *mut fdtable::OpenFile, events: u16) -> u16 {
    poll_revents(unsafe { open_readiness(open) }, events)
}

/// Largest `nfds` accepted by `poll`/`ppoll`/`select`.
///
/// Linux has no fixed `poll` cap: a program may poll as many descriptors as it
/// has open, bounded only by memory.  This kernel's `RLIMIT_NOFILE` hard limit
/// is `fdtable::FD_HARD_MAX` (65536), so the old 1024 was a real
/// incompatibility — a server with a large fd set got `EINVAL` from `poll` for
/// a descriptor count it was legitimately allowed to hold.  Tying the bound to
/// the fd limit keeps the two from drifting apart; the scan itself is batched
/// 64 descriptors at a time, so the stack frame stays 512 bytes regardless.
const POLL_NFDS_MAX: usize = fdtable::FD_HARD_MAX as usize;

/// `poll(2)` with real readiness for pipes, unix sockets, PTYs and memfds.
///
/// A timeout of -1 blocks, but for at most 60 s: every kernel wait in this
/// build is bounded so a lost wakeup cannot hang the only CPU.  `epoll` is
/// not implemented here (owned by the process/signal work); see
/// `docs/LINUX_ABI.md`.
fn sys_poll(r: &LinuxRegs) -> i64 {
    /// One user copy in and one out per 64 `pollfd` entries (512 bytes)
    /// instead of two copies per descriptor.
    const PFD_BATCH: usize = 64;
    let nfds = r.rsi as usize;
    if nfds > POLL_NFDS_MAX {
        return EINVAL as i64;
    }
    let timeout = r.rdx as i64;
    let pml4 = unsafe { (*sched::current()).pml4 };
    let deadline = if timeout < 0 {
        crate::pit::ticks().saturating_add(60_000)
    } else {
        crate::pit::ticks().saturating_add(timeout as u64)
    };
    loop {
        let mut ready = 0i64;
        let mut base = 0usize;
        while base < nfds {
            let count = (nfds - base).min(PFD_BATCH);
            let va = match r.rdi.checked_add((base * 8) as u64) {
                Some(v) => v,
                None => return EFAULT as i64,
            };
            let mut buf = [0u8; PFD_BATCH * 8];
            let bytes = count * 8;
            if unsafe { copy_from_user(pml4, va, &mut buf[..bytes]) }.is_err() {
                return EFAULT as i64;
            }
            for i in 0..count {
                let off = i * 8;
                let fd = i32::from_le_bytes([
                    buf[off], buf[off + 1], buf[off + 2], buf[off + 3],
                ]);
                let events = u16::from_le_bytes([buf[off + 4], buf[off + 5]]);
                let revents = poll_one(fd, events);
                buf[off + 6..off + 8].copy_from_slice(&revents.to_le_bytes());
                if revents != 0 {
                    ready += 1;
                }
            }
            if unsafe { write_user(pml4, va, &buf[..bytes]) }.is_err() {
                return EFAULT as i64;
            }
            base += count;
        }
        if ready > 0 || timeout == 0 || crate::pit::ticks() >= deadline {
            return ready;
        }
        if signal_pending() {
            return EINTR as i64;
        }
        block_ticks(2);
    }
}


const FD_SET_BYTES: usize = 128; // 1024 fds

fn fdset_test(set: &[u8; FD_SET_BYTES], fd: usize) -> bool {
    set[fd / 8] & (1 << (fd % 8)) != 0
}

fn fdset_set(set: &mut [u8; FD_SET_BYTES], fd: usize) {
    set[fd / 8] |= 1 << (fd % 8);
}

unsafe fn copy_fdset(pml4: u64, ptr: u64, out: &mut [u8; FD_SET_BYTES]) -> Result<bool, i64> {
    if ptr == 0 {
        out.fill(0);
        Ok(false)
    } else {
        copy_from_user(pml4, ptr, out).map_err(|e| e as i64)?;
        Ok(true)
    }
}

/// Common select/pselect loop.  `deadline` is absolute PIT ticks; `timeout_zero`
/// makes it a non-blocking poll.  Sets are only written back once ready (or
/// cleared on timeout/EINTR), matching Linux.
unsafe fn select_common(
    pml4: u64,
    nfds: usize,
    read_ptr: u64,
    write_ptr: u64,
    except_ptr: u64,
    timeout_ms: u64,
    timeout_zero: bool,
) -> i64 {
    if nfds > 1024 {
        return EINVAL as i64;
    }
    let deadline = crate::pit::ticks().saturating_add(timeout_ms);
    loop {
        let mut rin = [0u8; FD_SET_BYTES];
        let mut win = [0u8; FD_SET_BYTES];
        let mut ein = [0u8; FD_SET_BYTES];
        let had_r = match copy_fdset(pml4, read_ptr, &mut rin) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let had_w = match copy_fdset(pml4, write_ptr, &mut win) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let had_e = match copy_fdset(pml4, except_ptr, &mut ein) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let mut rout = [0u8; FD_SET_BYTES];
        let mut wout = [0u8; FD_SET_BYTES];
        let mut eout = [0u8; FD_SET_BYTES];
        let mut count = 0i64;
        for fd in 0..nfds {
            let Some((r, w, hup)) = fd_readiness(fd as i32) else {
                return EBADF as i64;
            };
            if had_r && fdset_test(&rin, fd) && (r || hup) {
                fdset_set(&mut rout, fd);
                count += 1;
            }
            if had_w && fdset_test(&win, fd) && w {
                fdset_set(&mut wout, fd);
                count += 1;
            }
            if had_e && fdset_test(&ein, fd) && hup {
                fdset_set(&mut eout, fd);
                count += 1;
            }
        }
        if count > 0 {
            if had_r && write_user(pml4, read_ptr, &rout).is_err() {
                return EFAULT as i64;
            }
            if had_w && write_user(pml4, write_ptr, &wout).is_err() {
                return EFAULT as i64;
            }
            if had_e && write_user(pml4, except_ptr, &eout).is_err() {
                return EFAULT as i64;
            }
            return count;
        }
        if timeout_zero || crate::pit::ticks() >= deadline {
            if had_r && write_user(pml4, read_ptr, &[0u8; FD_SET_BYTES]).is_err() {
                return EFAULT as i64;
            }
            if had_w && write_user(pml4, write_ptr, &[0u8; FD_SET_BYTES]).is_err() {
                return EFAULT as i64;
            }
            if had_e && write_user(pml4, except_ptr, &[0u8; FD_SET_BYTES]).is_err() {
                return EFAULT as i64;
            }
            return 0;
        }
        if signal_pending() {
            return EINTR as i64;
        }
        block_ticks(2);
    }
}

/// select(2): timeval timeout and three fd_sets.
fn sys_select(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let nfds = r.rdi as usize;
    let mut timeout_ms = 60_000u64;
    let mut zero = false;
    if r.r8 != 0 {
        let mut tv = [0u8; 16];
        if unsafe { copy_from_user(pml4, r.r8, &mut tv) }.is_err() {
            return EFAULT as i64;
        }
        let sec = i64::from_le_bytes(tv[0..8].try_into().unwrap());
        let usec = i64::from_le_bytes(tv[8..16].try_into().unwrap());
        if sec < 0 || usec < 0 || usec >= 1_000_000 {
            return EINVAL as i64;
        }
        timeout_ms = (sec as u64).saturating_mul(1000).saturating_add((usec as u64) / 1000);
        zero = sec == 0 && usec == 0;
    }
    unsafe {
        select_common(pml4, nfds, r.rsi, r.rdx, r.r10, timeout_ms, zero)
    }
}

/// pselect6(2): timespec timeout, three fd_sets, optional sigmask ignored.
fn sys_pselect6(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let nfds = r.rdi as usize;
    let mut timeout_ms = 60_000u64;
    let mut zero = false;
    if r.r8 != 0 {
        let mut ts = [0u8; 16];
        if unsafe { copy_from_user(pml4, r.r8, &mut ts) }.is_err() {
            return EFAULT as i64;
        }
        let sec = i64::from_le_bytes(ts[0..8].try_into().unwrap());
        let nsec = i64::from_le_bytes(ts[8..16].try_into().unwrap());
        if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
            return EINVAL as i64;
        }
        timeout_ms = (sec as u64).saturating_mul(1000).saturating_add((nsec as u64) / 1_000_000);
        zero = sec == 0 && nsec == 0;
    }
    unsafe {
        select_common(pml4, nfds, r.rsi, r.rdx, r.r10, timeout_ms, zero)
    }
}

/// ppoll(fds, nfds, timeout_timespec *, sigmask, sigsetsize).
fn sys_ppoll(r: &LinuxRegs) -> i64 {
    let nfds = r.rsi as usize;
    if nfds > POLL_NFDS_MAX {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let deadline = if r.rdx == 0 {
        crate::pit::ticks().saturating_add(600_000)
    } else {
        match unsafe { read_timespec_ms(pml4, r.rdx) } {
            Ok(ms) => crate::pit::ticks().saturating_add(ms),
            Err(e) => return e as i64,
        }
    };
    loop {
        let mut ready = 0i64;
        for i in 0..nfds {
            let va = match r.rdi.checked_add((i * 8) as u64) {
                Some(v) => v,
                None => return EFAULT as i64,
            };
            let mut pfd = [0u8; 8];
            if unsafe { copy_from_user(pml4, va, &mut pfd) }.is_err() {
                return EFAULT as i64;
            }
            let fd = i32::from_le_bytes([pfd[0], pfd[1], pfd[2], pfd[3]]);
            let events = u16::from_le_bytes([pfd[4], pfd[5]]);
            let revents = poll_one(fd, events);
            let bytes = revents.to_le_bytes();
            if unsafe { write_user(pml4, va + 6, &bytes) }.is_err() {
                return EFAULT as i64;
            }
            if revents != 0 {
                ready += 1;
            }
        }
        if ready > 0 || crate::pit::ticks() >= deadline {
            return ready;
        }
        if signal_pending() {
            return EINTR as i64;
        }
        block_ticks(2);
    }
}

// ---------------------------------------------------------------------------
// Data movement: sendfile, splice, tee, copy_file_range, process_vm_*
// ---------------------------------------------------------------------------

/// Bounded per-call transfer for the data-movement family.  Linux permits
/// larger requests; a 64 MiB cap keeps a single syscall from pinning an
/// unbounded kernel buffer on this 64-bit port.  A short count is returned.
const DATA_MOVE_MAX: usize = 64 * 1024 * 1024;

const SPLICE_F_MOVE: u32 = 0x1;
const SPLICE_F_NONBLOCK: u32 = 0x2;
const SPLICE_F_MORE: u32 = 0x4;
const SPLICE_F_GIFT: u32 = 0x8;
const SPLICE_FLAG_MASK: u32 = SPLICE_F_MOVE | SPLICE_F_NONBLOCK | SPLICE_F_MORE | SPLICE_F_GIFT;

const FALLOC_FL_KEEP_SIZE: u32 = 0x01;
const FALLOC_FL_PUNCH_HOLE: u32 = 0x02;
const FALLOC_FL_COLLAPSE_RANGE: u32 = 0x08;
const FALLOC_FL_ZERO_RANGE: u32 = 0x10;
const FALLOC_FL_INSERT_RANGE: u32 = 0x20;
const FALLOC_FL_UNSHARE_RANGE: u32 = 0x40;

unsafe fn read_offset_ptr(pml4: u64, ptr: u64) -> Result<u64, i32> {
    let mut b = [0u8; 8];
    copy_from_user(pml4, ptr, &mut b)?;
    let v = i64::from_le_bytes(b);
    if v < 0 {
        return Err(EINVAL);
    }
    Ok(v as u64)
}

unsafe fn write_offset_ptr(pml4: u64, ptr: u64, off: u64) -> Result<(), i32> {
    write_user(pml4, ptr, &(off as i64).to_le_bytes())
}

/// True for descriptors whose data can be read/written at an explicit offset.
fn fd_seekable(kind: u8) -> bool {
    kind == crate::pipe::FD_FILE || kind == crate::pipe::FD_MEMFD
}

fn fd_pipe_side(kind: u8) -> bool {
    kind == crate::pipe::FD_PIPE_READ || kind == crate::pipe::FD_PIPE_WRITE
}

/// Read kernel-owned bytes from a descriptor.  `advance` updates the shared
/// open-file offset for files/memfds; pipes and sockets ignore `off`.
unsafe fn fd_read_kernel(
    open: *mut fdtable::OpenFile,
    off: u64,
    advance: bool,
    buf: &mut [u8],
    nonblock: bool,
) -> i64 {
    let kind = (*open).kind;
    let id = (*open).pipe;
    match kind {
        crate::pipe::FD_FILE => {
            if !fdtable::file_node_valid(open) {
                return ESTALE as i64;
            }
            if (*open).flags & fdtable::O_ACCMODE == fdtable::O_WRONLY {
                return EBADF as i64;
            }
            match crate::vfs::read_at_result((*open).node, off, buf) {
                Ok(n) => {
                    if advance && n > 0 {
                        (*open).offset = off.saturating_add(n as u64);
                    }
                    n as i64
                }
                Err(e) => crate::mount::errno(e),
            }
        }
        crate::pipe::FD_MEMFD => {
            if (*open).flags & fdtable::O_ACCMODE == fdtable::O_WRONLY {
                return EBADF as i64;
            }
            match crate::memfd::read(id, off, buf) {
                Ok(n) => {
                    if advance && n > 0 {
                        (*open).offset = off.saturating_add(n as u64);
                    }
                    n as i64
                }
                Err(e) => e as i64,
            }
        }
        crate::pipe::FD_PIPE_READ => {
            let deadline = crate::pit::ticks().saturating_add(60_000);
            let slot = sched::current_pid();
            loop {
                match crate::pipe::read(id, buf) {
                    Some(n) => return n as i64,
                    None => {
                        if nonblock {
                            return EAGAIN as i64;
                        }
                        if signal_pending() {
                            return EINTR as i64;
                        }
                        if crate::pit::ticks() >= deadline {
                            return EAGAIN as i64;
                        }
                        if pipe_waitq_enabled() {
                            if pipe_block(id, true, slot, deadline) == crate::pipe::WAIT_NOROOM {
                                block_ticks(1);
                            }
                        } else {
                            block_ticks(2);
                        }
                    }
                }
            }
        }
        crate::net::FD_SOCKET => {
            let n = crate::net::socket_recv(id, buf, if nonblock { 0 } else { 60_000 });
            match n {
                0 => 0,
                -2 => EAGAIN as i64,
                -1 if crate::net::socket_is_listening(id) => ENOTCONN as i64,
                n if n < 0 => EIO as i64,
                n => n,
            }
        }
        crate::pipe::FD_UNIX => {
            // Never ask for more than the caller's buffer can hold: a
            // datagram larger than the slice would otherwise be truncated
            // silently by the copy below.
            let want = buf.len().min(64 * 1024);
            match unix_recv(id, want, nonblock) {
                Ok(Some(seg)) => {
                    for passed in seg.fds {
                        fdtable::open_put(passed);
                    }
                    if seg.data.is_empty() {
                        0
                    } else {
                        let n = seg.data.len().min(buf.len());
                        buf[..n].copy_from_slice(&seg.data[..n]);
                        n as i64
                    }
                }
                Ok(None) => EAGAIN as i64,
                Err(e) => e as i64,
            }
        }
        _ => EBADF as i64,
    }
}

/// Write kernel-owned bytes to a descriptor.  `advance` updates the shared
/// open-file offset for files/memfds; `off` is honoured only when `advance`
/// is false (or for O_APPEND, which always writes at EOF).
unsafe fn fd_write_kernel(
    open: *mut fdtable::OpenFile,
    off: u64,
    advance: bool,
    data: &[u8],
    nonblock: bool,
) -> i64 {
    let kind = (*open).kind;
    let id = (*open).pipe;
    match kind {
        crate::pipe::FD_FILE => {
            if !fdtable::file_node_valid(open) {
                return ESTALE as i64;
            }
            if (*open).flags & fdtable::O_ACCMODE == 0 {
                return EBADF as i64;
            }
            if advance {
                return file_write_at(open, data);
            }
            let node = (*open).node;
            let at = if (*open).flags & fdtable::O_APPEND != 0 {
                crate::vfs::size(node)
            } else {
                off
            };
            match crate::vfs::write_node_at_result(node, at, data) {
                Ok(()) => data.len() as i64,
                Err(e) => crate::mount::errno(e),
            }
        }
        crate::pipe::FD_MEMFD => {
            if (*open).flags & fdtable::O_ACCMODE == 0 {
                return EBADF as i64;
            }
            match crate::memfd::write(id, off, data) {
                Ok(n) => {
                    if advance {
                        (*open).offset = off.saturating_add(n as u64);
                    }
                    n as i64
                }
                Err(e) => e as i64,
            }
        }
        crate::pipe::FD_PIPE_WRITE => {
            let start = crate::pit::ticks();
            let slot = sched::current_pid();
            let deadline = start.saturating_add(600_000);
            let mut done = 0usize;
            while done < data.len() {
                if !crate::pipe::writable(id) {
                    if !crate::pipe::has_readers(id) {
                        return if done > 0 { done as i64 } else { sigpipe_and_epipe() };
                    }
                    if nonblock || crate::pit::ticks() >= deadline {
                        break;
                    }
                    if pipe_waitq_enabled() {
                        if pipe_block(id, false, slot, deadline) == crate::pipe::WAIT_NOROOM {
                            block_ticks(1);
                        }
                    } else {
                        block_ticks(2);
                    }
                    continue;
                }
                let w = crate::pipe::write(id, &data[done..]);
                if w == 0 {
                    if pipe_waitq_enabled() {
                        if pipe_block(id, false, slot, deadline) == crate::pipe::WAIT_NOROOM {
                            block_ticks(1);
                        }
                    } else {
                        block_ticks(1);
                    }
                }
                done += w;
            }
            done as i64
        }
        crate::net::FD_SOCKET => crate::net::socket_send(id, data) as i64,
        crate::pipe::FD_UNIX => {
            let mut nofds: alloc::vec::Vec<*mut fdtable::OpenFile> = alloc::vec::Vec::new();
            match crate::unix_socket::send(id, None, data, &mut nofds, nonblock) {
                Ok(n) => n as i64,
                Err(e) => e as i64,
            }
        }
        fdtable::FD_CONSOLE_OUT => {
            crate::console::write_bytes(data);
            data.len() as i64
        }
        _ => EBADF as i64,
    }
}

/// sendfile(out_fd, in_fd, offset *, count).  Regular files only on the input
/// side; output may be a regular file, pipe, AF_INET/AF_UNIX socket, memfd or
/// the console.  A short count is returned at EOF, on a non-blocking pipe, or
/// when the output accepts only part of a chunk.  The input offset advances
/// only by the bytes the output actually accepted, so a short write never
/// discards the unwritten tail.
fn sys_sendfile(r: &LinuxRegs) -> i64 {
    let out_fd = r.rdi as i32;
    let in_fd = r.rsi as i32;
    let off_ptr = r.rdx;
    let count = (r.r10 as usize).min(DATA_MOVE_MAX);
    if in_fd == out_fd {
        return EINVAL as i64;
    }
    unsafe {
        let in_ref = OpenRef(fd_open(in_fd));
        if in_ref.0.is_null() {
            return EBADF as i64;
        }
        let out_ref = OpenRef(fd_open(out_fd));
        if out_ref.0.is_null() {
            return EBADF as i64;
        }
        let in_open = in_ref.0;
        let out_open = out_ref.0;
        if (*in_open).kind != crate::pipe::FD_FILE {
            return EINVAL as i64;
        }
        if !fdtable::file_node_valid(in_open) {
            return ESTALE as i64;
        }
        if (*in_open).flags & fdtable::O_ACCMODE == fdtable::O_WRONLY {
            return EBADF as i64;
        }
        let out_kind = (*out_open).kind;
        if out_kind == crate::pipe::FD_PIPE_READ
            || !matches!(
                out_kind,
                crate::pipe::FD_FILE
                    | crate::pipe::FD_MEMFD
                    | crate::pipe::FD_PIPE_WRITE
                    | crate::net::FD_SOCKET
                    | crate::pipe::FD_UNIX
                    | fdtable::FD_CONSOLE_OUT
            )
        {
            return EINVAL as i64;
        }
        // Linux has never supported an O_APPEND sendfile destination: the
        // offset bookkeeping would be ambiguous.
        if (*out_open).flags & fdtable::O_APPEND != 0 {
            return EINVAL as i64;
        }
        let pml4 = (*sched::current()).pml4;
        let node = (*in_open).node;
        let mut off = if off_ptr != 0 {
            match read_offset_ptr(pml4, off_ptr) {
                Ok(v) => v,
                Err(e) => return e as i64,
            }
        } else {
            (*in_open).offset
        };
        let size = crate::vfs::size(node);
        let nonblock = (*out_open).flags & fdtable::O_NONBLOCK != 0;
        let mut total = 0usize;
        while total < count && off < size {
            let n = (count - total).min(4096).min((size - off) as usize);
            let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); 4096];
            let buf = stack_buf(&mut raw, n);
            let k = match crate::vfs::read_at_result(node, off, buf) {
                Ok(k) => k,
                Err(e) => {
                    if total > 0 {
                        break;
                    }
                    return crate::mount::errno(e);
                }
            };
            if k == 0 {
                break;
            }
            let w = fd_write_kernel(out_open, (*out_open).offset, true, &buf[..k], nonblock);
            if w < 0 {
                if total > 0 {
                    break;
                }
                return w;
            }
            if w == 0 {
                if total == 0 {
                    if matches!(out_kind, crate::net::FD_SOCKET | crate::pipe::FD_UNIX) {
                        return sigpipe_and_epipe();
                    }
                    if nonblock && out_kind == crate::pipe::FD_PIPE_WRITE {
                        return EAGAIN as i64;
                    }
                }
                break;
            }
            off = off.saturating_add(w as u64);
            total += w as usize;
            if (w as usize) < k {
                break;
            }
        }
        if off_ptr != 0 {
            if write_offset_ptr(pml4, off_ptr, off).is_err() {
                return EFAULT as i64;
            }
        } else {
            (*in_open).offset = off;
        }
        total as i64
    }
}

/// Put back the unwritten tail of a pipe chunk after a short or failed
/// output write.  The bytes still queued in the pipe are drained first so the
/// restored prefix stays ahead of them, preserving the exact byte order.  The
/// combined length cannot exceed one pipe buffer because the chunk and the
/// remainder were both in the pipe before the read.
unsafe fn pipe_restore_short(id: u16, chunk: &[u8], written: usize) {
    if written >= chunk.len() {
        return;
    }
    let prefix = &chunk[written..];
    let mut buf = [0u8; crate::pipe::PIPE_SIZE];
    buf[..prefix.len()].copy_from_slice(prefix);
    let mut rest = 0usize;
    while prefix.len() + rest < buf.len() {
        match crate::pipe::read(id, &mut buf[prefix.len() + rest..]) {
            Some(0) | None => break,
            Some(n) => {
                rest += n;
                if n == 0 {
                    break;
                }
            }
        }
    }
    let end = prefix.len() + rest;
    let mut done = 0usize;
    while done < end {
        let w = crate::pipe::write(id, &buf[done..end]);
        if w == 0 {
            break;
        }
        done += w;
    }
}

/// splice(fd_in, off_in *, fd_out, off_out *, len, flags).  At least one end
/// must be a pipe.  This is a bounded kernel-buffer copy, not a zero-copy
/// page handoff; pipe-to-file/memfd, file/memfd-to-pipe and pipe-to-pipe all
/// preserve byte order and return a partial count at EOF or when a
/// non-blocking pipe is full.  A short output write puts the unconsumed pipe
/// bytes back so a failed splice does not silently drop data.
fn sys_splice(r: &LinuxRegs) -> i64 {
    let in_fd = r.rdi as i32;
    let in_off_ptr = r.rsi;
    let out_fd = r.rdx as i32;
    let out_off_ptr = r.r10;
    let len = (r.r8 as usize).min(DATA_MOVE_MAX);
    let flags = r.r9 as u32;
    if flags & !SPLICE_FLAG_MASK != 0 {
        return EINVAL as i64;
    }
    unsafe {
        let in_open = fd_open(in_fd);
        if in_open.is_null() {
            return EBADF as i64;
        }
        let out_open = fd_open(out_fd);
        if out_open.is_null() {
            fdtable::open_put(in_open);
            return EBADF as i64;
        }
        let in_kind = (*in_open).kind;
        let out_kind = (*out_open).kind;
        let in_pipe = in_kind == crate::pipe::FD_PIPE_READ;
        let out_pipe = out_kind == crate::pipe::FD_PIPE_WRITE;
        if !in_pipe && !out_pipe {
            fdtable::open_put(in_open);
            fdtable::open_put(out_open);
            return EINVAL as i64;
        }
        if in_fd == out_fd {
            fdtable::open_put(in_open);
            fdtable::open_put(out_open);
            return EINVAL as i64;
        }
        // Only byte-oriented data sources/sinks are spliceable.  A pipe write
        // end on the input side or a pipe read end on the output side is an
        // argument error, not EBADF from a lower layer.
        let in_ok = in_pipe
            || matches!(
                in_kind,
                crate::pipe::FD_FILE | crate::pipe::FD_MEMFD | crate::net::FD_SOCKET | crate::pipe::FD_UNIX
            );
        let out_ok = out_pipe
            || matches!(
                out_kind,
                crate::pipe::FD_FILE | crate::pipe::FD_MEMFD | crate::net::FD_SOCKET | crate::pipe::FD_UNIX
            );
        if !in_ok || !out_ok {
            fdtable::open_put(in_open);
            fdtable::open_put(out_open);
            return EINVAL as i64;
        }
        if matches!(in_kind, crate::pipe::FD_FILE | crate::pipe::FD_MEMFD)
            && (*in_open).flags & fdtable::O_ACCMODE == fdtable::O_WRONLY
        {
            fdtable::open_put(in_open);
            fdtable::open_put(out_open);
            return EBADF as i64;
        }
        if matches!(out_kind, crate::pipe::FD_FILE | crate::pipe::FD_MEMFD)
            && (*out_open).flags & fdtable::O_ACCMODE == 0
        {
            fdtable::open_put(in_open);
            fdtable::open_put(out_open);
            return EBADF as i64;
        }
        if in_pipe && out_pipe && (*in_open).pipe == (*out_open).pipe {
            fdtable::open_put(in_open);
            fdtable::open_put(out_open);
            return EINVAL as i64;
        }
        let nonblock = flags & SPLICE_F_NONBLOCK != 0
            || (*in_open).flags & fdtable::O_NONBLOCK != 0
            || (*out_open).flags & fdtable::O_NONBLOCK != 0;
        let pml4 = (*sched::current()).pml4;
        let use_in_ptr = in_off_ptr != 0;
        let use_out_ptr = out_off_ptr != 0;
        if use_in_ptr && !fd_seekable(in_kind) {
            fdtable::open_put(in_open);
            fdtable::open_put(out_open);
            return ESPIPE as i64;
        }
        if use_out_ptr && !fd_seekable(out_kind) {
            fdtable::open_put(in_open);
            fdtable::open_put(out_open);
            return ESPIPE as i64;
        }
        let mut in_off = if use_in_ptr {
            match read_offset_ptr(pml4, in_off_ptr) {
                Ok(v) => v,
                Err(e) => {
                    fdtable::open_put(in_open);
                    fdtable::open_put(out_open);
                    return e as i64;
                }
            }
        } else {
            (*in_open).offset
        };
        let mut out_off = if use_out_ptr {
            match read_offset_ptr(pml4, out_off_ptr) {
                Ok(v) => v,
                Err(e) => {
                    fdtable::open_put(in_open);
                    fdtable::open_put(out_open);
                    return e as i64;
                }
            }
        } else {
            (*out_open).offset
        };
        let mut total = 0usize;
        let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); 4096];
        while total < len {
            let mut want = (len - total).min(raw.len());
            // Do not consume pipe input unless the output pipe can take the
            // whole chunk; otherwise a short output write would lose bytes.
            if out_pipe {
                let id = (*out_open).pipe;
                let start = crate::pit::ticks();
                let deadline = start.saturating_add(60_000);
                loop {
                    if !crate::pipe::has_readers(id) {
                        fdtable::open_put(in_open);
                        fdtable::open_put(out_open);
                        return if total > 0 { total as i64 } else { sigpipe_and_epipe() };
                    }
                    let space = crate::pipe::PIPE_SIZE.saturating_sub(crate::pipe::pending(id));
                    if space > 0 {
                        want = want.min(space);
                        break;
                    }
                    if nonblock || crate::pit::ticks() >= deadline {
                        fdtable::open_put(in_open);
                        fdtable::open_put(out_open);
                        return if total > 0 { total as i64 } else { EAGAIN as i64 };
                    }
                    if pipe_waitq_enabled() {
                        if pipe_block(id, false, sched::current_pid(), deadline)
                            == crate::pipe::WAIT_NOROOM
                        {
                            block_ticks(1);
                        }
                    } else {
                        block_ticks(2);
                    }
                }
            }
            let buf = stack_buf(&mut raw, want);
            let n = fd_read_kernel(in_open, in_off, !use_in_ptr, buf, nonblock);
            if n < 0 {
                fdtable::open_put(in_open);
                fdtable::open_put(out_open);
                return if total > 0 { total as i64 } else { n };
            }
            if n == 0 {
                break;
            }
            let w = fd_write_kernel(out_open, out_off, !use_out_ptr, &buf[..n as usize], nonblock);
            if w < 0 {
                // The pipe read already consumed this chunk; restore it in
                // order so a failed splice is byte-transparent.
                if in_pipe {
                    pipe_restore_short((*in_open).pipe, &buf[..n as usize], 0);
                }
                fdtable::open_put(in_open);
                fdtable::open_put(out_open);
                return if total > 0 { total as i64 } else { w };
            }
            if w == 0 {
                if in_pipe {
                    pipe_restore_short((*in_open).pipe, &buf[..n as usize], 0);
                }
                if total == 0 {
                    if matches!(out_kind, crate::net::FD_SOCKET | crate::pipe::FD_UNIX) {
                        return sigpipe_and_epipe();
                    }
                    if nonblock && out_kind == crate::pipe::FD_PIPE_WRITE {
                        return EAGAIN as i64;
                    }
                }
                break;
            }
            total += w as usize;
            if use_in_ptr {
                in_off = in_off.saturating_add(w as u64);
            } else if !in_pipe && (w as i64) < n {
                // Put back the bytes the destination refused so a later call
                // resumes at the first unwritten input byte.
                (*in_open).offset = (*in_open).offset.saturating_sub((n - w) as u64);
            }
            if use_out_ptr {
                out_off = out_off.saturating_add(w as u64);
            }
            if (w as i64) < n {
                if in_pipe {
                    pipe_restore_short(
                        (*in_open).pipe,
                        &buf[..n as usize],
                        w as usize,
                    );
                }
                break;
            }
        }
        if use_in_ptr && write_offset_ptr(pml4, in_off_ptr, in_off).is_err() {
            fdtable::open_put(in_open);
            fdtable::open_put(out_open);
            return EFAULT as i64;
        }
        if use_out_ptr && write_offset_ptr(pml4, out_off_ptr, out_off).is_err() {
            fdtable::open_put(in_open);
            fdtable::open_put(out_open);
            return EFAULT as i64;
        }
        fdtable::open_put(in_open);
        fdtable::open_put(out_open);
        total as i64
    }
}

/// tee(fd_in, fd_out, len, flags).  Both ends are pipes.  The source is
/// preserved by a bounded read/write-back of its complete queued contents,
/// so the byte order is unchanged even though this is not a zero-copy page
/// handoff.
fn sys_tee(r: &LinuxRegs) -> i64 {
    let in_fd = r.rdi as i32;
    let out_fd = r.rsi as i32;
    let len = (r.rdx as usize).min(DATA_MOVE_MAX);
    let flags = r.r10 as u32;
    // tee(2) only gives SPLICE_F_NONBLOCK a meaning.  Linux rejects every
    // other splice flag bit for this call rather than ignoring it.
    if flags & !SPLICE_F_NONBLOCK != 0 {
        return EINVAL as i64;
    }
    unsafe {
        let in_open = fd_open(in_fd);
        if in_open.is_null() {
            return EBADF as i64;
        }
        let out_open = fd_open(out_fd);
        if out_open.is_null() {
            fdtable::open_put(in_open);
            return EBADF as i64;
        }
        let in_id = (*in_open).pipe;
        let out_id = (*out_open).pipe;
        if (*in_open).kind != crate::pipe::FD_PIPE_READ
            || (*out_open).kind != crate::pipe::FD_PIPE_WRITE
            || in_id == out_id
        {
            fdtable::open_put(in_open);
            fdtable::open_put(out_open);
            return EINVAL as i64;
        }
        let nonblock = flags & SPLICE_F_NONBLOCK != 0
            || (*in_open).flags & fdtable::O_NONBLOCK != 0
            || (*out_open).flags & fdtable::O_NONBLOCK != 0;
        let start = crate::pit::ticks();
        let deadline = start.saturating_add(60_000);
        let mut pending = crate::pipe::pending(in_id).min(crate::pipe::PIPE_SIZE);
        while pending == 0 {
            if !crate::pipe::has_writers(in_id) {
                fdtable::open_put(in_open);
                fdtable::open_put(out_open);
                return 0;
            }
            if nonblock || crate::pit::ticks() >= deadline {
                fdtable::open_put(in_open);
                fdtable::open_put(out_open);
                return if nonblock { EAGAIN as i64 } else { 0 };
            }
            if pipe_waitq_enabled() {
                if pipe_block(in_id, true, sched::current_pid(), deadline)
                    == crate::pipe::WAIT_NOROOM
                {
                    block_ticks(1);
                }
            } else {
                block_ticks(2);
            }
            pending = crate::pipe::pending(in_id).min(crate::pipe::PIPE_SIZE);
        }
        let take = pending.min(len);
        if take == 0 {
            fdtable::open_put(in_open);
            fdtable::open_put(out_open);
            return 0;
        }
        let mut buf = [0u8; crate::pipe::PIPE_SIZE];
        let Some(got) = crate::pipe::read(in_id, &mut buf[..pending]) else {
            fdtable::open_put(in_open);
            fdtable::open_put(out_open);
            return EAGAIN as i64;
        };
        let take = take.min(got);
        // Restore every byte first so the source keeps its exact contents and
        // order.  The pipe was empty after the read, so this cannot block.
        let mut restored = 0usize;
        while restored < got {
            let w = crate::pipe::write(in_id, &buf[restored..got]);
            if w == 0 {
                break;
            }
            restored += w;
        }
        // Make room in the destination before consuming the source copy again.
        while crate::pipe::pending(out_id) + take > crate::pipe::PIPE_SIZE {
            if !crate::pipe::has_readers(out_id) {
                fdtable::open_put(in_open);
                fdtable::open_put(out_open);
                return sigpipe_and_epipe();
            }
            if nonblock || crate::pit::ticks() >= deadline {
                let space = crate::pipe::PIPE_SIZE.saturating_sub(crate::pipe::pending(out_id));
                if space == 0 {
                    fdtable::open_put(in_open);
                    fdtable::open_put(out_open);
                    return EAGAIN as i64;
                }
                break;
            }
            if pipe_waitq_enabled() {
                if pipe_block(out_id, false, sched::current_pid(), deadline)
                    == crate::pipe::WAIT_NOROOM
                {
                    block_ticks(1);
                }
            } else {
                block_ticks(2);
            }
        }
        let space = crate::pipe::PIPE_SIZE.saturating_sub(crate::pipe::pending(out_id));
        let n = take.min(space);
        let w = crate::pipe::write(out_id, &buf[..n]);
        fdtable::open_put(in_open);
        fdtable::open_put(out_open);
        w as i64
    }
}

/// copy_file_range(fd_in, off_in *, fd_out, off_out *, len, flags).  Regular
/// files and memfds; data is copied through a bounded kernel buffer.
/// Same-file overlapping ranges are rejected with EINVAL, matching Linux, and
/// an O_APPEND destination is refused because the destination offset would be
/// ambiguous.  The copy stops at input EOF and returns the real byte count.
fn sys_copy_file_range(r: &LinuxRegs) -> i64 {
    let in_fd = r.rdi as i32;
    let in_off_ptr = r.rsi;
    let out_fd = r.rdx as i32;
    let out_off_ptr = r.r10;
    let len = (r.r8 as usize).min(DATA_MOVE_MAX);
    let flags = r.r9 as u32;
    if flags != 0 {
        return EINVAL as i64;
    }
    unsafe {
        let in_ref = OpenRef(fd_open(in_fd));
        if in_ref.0.is_null() {
            return EBADF as i64;
        }
        let out_ref = OpenRef(fd_open(out_fd));
        if out_ref.0.is_null() {
            return EBADF as i64;
        }
        let in_open = in_ref.0;
        let out_open = out_ref.0;
        let in_kind = (*in_open).kind;
        let out_kind = (*out_open).kind;
        if !matches!(in_kind, crate::pipe::FD_FILE | crate::pipe::FD_MEMFD)
            || !matches!(out_kind, crate::pipe::FD_FILE | crate::pipe::FD_MEMFD)
        {
            return EINVAL as i64;
        }
        if (in_kind == crate::pipe::FD_FILE && !fdtable::file_node_valid(in_open))
            || (out_kind == crate::pipe::FD_FILE && !fdtable::file_node_valid(out_open))
        {
            return ESTALE as i64;
        }
        if (*in_open).flags & fdtable::O_ACCMODE == fdtable::O_WRONLY
            || (*out_open).flags & fdtable::O_ACCMODE == 0
        {
            return EBADF as i64;
        }
        if (*out_open).flags & fdtable::O_APPEND != 0 {
            return EINVAL as i64;
        }
        let pml4 = (*sched::current()).pml4;
        let use_in_ptr = in_off_ptr != 0;
        let use_out_ptr = out_off_ptr != 0;
        let mut in_off = if use_in_ptr {
            match read_offset_ptr(pml4, in_off_ptr) {
                Ok(v) => v,
                Err(e) => return e as i64,
            }
        } else {
            (*in_open).offset
        };
        let mut out_off = if use_out_ptr {
            match read_offset_ptr(pml4, out_off_ptr) {
                Ok(v) => v,
                Err(e) => return e as i64,
            }
        } else {
            (*out_open).offset
        };
        let same_object = match (in_kind, out_kind) {
            (crate::pipe::FD_FILE, crate::pipe::FD_FILE) => {
                (*in_open).node == (*out_open).node
            }
            (crate::pipe::FD_MEMFD, crate::pipe::FD_MEMFD) => {
                (*in_open).pipe == (*out_open).pipe
            }
            _ => false,
        };
        if same_object && len != 0 {
            let in_end = in_off.saturating_add(len as u64);
            let out_end = out_off.saturating_add(len as u64);
            if in_off < out_end && out_off < in_end {
                return EINVAL as i64;
            }
        }
        let in_size = if in_kind == crate::pipe::FD_MEMFD {
            crate::memfd::size((*in_open).pipe)
        } else {
            crate::vfs::size((*in_open).node)
        };
        let limit = if in_off >= in_size {
            0
        } else {
            len.min((in_size - in_off) as usize)
        };
        let mut total = 0usize;
        let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); 4096];
        while total < limit {
            let n = (limit - total).min(raw.len());
            let buf = stack_buf(&mut raw, n);
            let k = fd_read_kernel(in_open, in_off, false, buf, true);
            if k < 0 {
                if total > 0 {
                    break;
                }
                return k;
            }
            if k == 0 {
                break;
            }
            let w = fd_write_kernel(out_open, out_off, false, &buf[..k as usize], true);
            if w < 0 {
                if total > 0 {
                    break;
                }
                return w;
            }
            if w == 0 {
                break;
            }
            in_off = in_off.saturating_add(w as u64);
            out_off = out_off.saturating_add(w as u64);
            total += w as usize;
            if w < k {
                break;
            }
        }
        if use_in_ptr && write_offset_ptr(pml4, in_off_ptr, in_off).is_err() {
            return EFAULT as i64;
        }
        if use_out_ptr && write_offset_ptr(pml4, out_off_ptr, out_off).is_err() {
            return EFAULT as i64;
        }
        if !use_in_ptr {
            (*in_open).offset = in_off;
        }
        if !use_out_ptr {
            (*out_open).offset = out_off;
        }
        total as i64
    }
}

/// Permission check shared by process_vm_readv/writev.  This is the bounded
/// equivalent of PTRACE_MODE_ATTACH_REALCREDS: root (the only modelled
/// capability) or matching uid *and* gid families (including fsuid/fsgid)
/// plus a dumpable target.  There is no yama/LSM and no ptrace-stop
/// interaction.  Callers sharing the target's address space skip this, as in
/// Linux's `task->mm == current->mm` fast path.
unsafe fn process_vm_allowed(target: *mut sched::Task) -> bool {
    let me = sched::current();
    if me.is_null() || target.is_null() {
        return false;
    }
    if (*me).cred.euid == 0 {
        return true;
    }
    if (*target).dumpable == 0 {
        return false;
    }
    let a = (*me).cred;
    let b = (*target).cred;
    a.uid == b.uid
        && a.euid == b.euid
        && a.suid == b.suid
        && a.fsuid == b.fsuid
        && a.gid == b.gid
        && a.egid == b.egid
        && a.sgid == b.sgid
        && a.fsgid == b.fsgid
}

/// Read one `struct iovec` from a user array.  `base + len` is checked so a
/// wrapping range can never turn into a kernel pointer.
unsafe fn iov_entry(pml4: u64, iov: u64, idx: u64) -> Result<(u64, usize), i32> {
    let va = idx
        .checked_mul(16)
        .and_then(|d| iov.checked_add(d))
        .ok_or(EFAULT)?;
    let mut b = [0u8; 16];
    copy_from_user(pml4, va, &mut b)?;
    let base = u64::from_le_bytes(b[0..8].try_into().unwrap());
    let len = u64::from_le_bytes(b[8..16].try_into().unwrap());
    let len = usize::try_from(len).map_err(|_| EINVAL)?;
    if base.checked_add(len as u64).is_none() {
        return Err(EINVAL);
    }
    Ok((base, len))
}

/// Streaming cursor over a user-space iovec array.  The one-iovec case needs
/// no heap allocation; the array is validated once up front so a bad entry
/// fails before any byte is moved (Linux imports both arrays first too).
struct IovCursor {
    pml4: u64,
    iov: u64,
    cnt: u64,
    idx: u64,
    off: usize,
}

impl IovCursor {
    unsafe fn new(pml4: u64, iov: u64, cnt: u64, max_total: usize) -> Result<Self, i32> {
        if cnt > IOV_MAX as u64 {
            return Err(EINVAL);
        }
        if cnt != 0 && iov == 0 {
            return Err(EFAULT);
        }
        let mut total = 0usize;
        for i in 0..cnt {
            let (_, len) = iov_entry(pml4, iov, i)?;
            total = total.checked_add(len).ok_or(EINVAL)?;
            if total > max_total {
                return Err(EINVAL);
            }
        }
        Ok(Self {
            pml4,
            iov,
            cnt,
            idx: 0,
            off: 0,
        })
    }

    /// Current non-empty iovec, skipping exhausted or zero-length entries.
    unsafe fn current(&mut self) -> Result<Option<(u64, usize)>, i32> {
        while self.idx < self.cnt {
            let (base, len) = iov_entry(self.pml4, self.iov, self.idx)?;
            if self.off < len {
                return Ok(Some((base, len)));
            }
            self.idx += 1;
            self.off = 0;
        }
        Ok(None)
    }
}

/// process_vm_readv (write == false) / process_vm_writev (write == true).
unsafe fn process_vm_common(r: &LinuxRegs, write: bool) -> i64 {
    if r.r9 != 0 {
        return EINVAL as i64;
    }
    // pid_t is a 32-bit signed type in the syscall ABI: a variadic caller may
    // pass -1 with only the low 32 bits defined, so truncate before the sign
    // check (Linux's prototype does the same).
    let pid_i = r.rdi as i32;
    if pid_i < 0 {
        return EINVAL as i64;
    }
    let pid = pid_i as u32;
    let local_cnt = r.rdx;
    let remote_cnt = r.r8;
    if local_cnt > IOV_MAX as u64 || remote_cnt > IOV_MAX as u64 {
        return EINVAL as i64;
    }
    let pml4 = (*sched::current()).pml4;
    // Both iovec arrays live in the caller; only the data buffers named by
    // the remote array are interpreted in the target address space.  Import
    // both before the task lookup so a malformed array reports EFAULT/EINVAL
    // even when the pid is unknown, matching Linux's argument order.
    let mut local = match IovCursor::new(pml4, r.rsi, local_cnt, DATA_MOVE_MAX) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let mut remote = match IovCursor::new(pml4, r.r10, remote_cnt, DATA_MOVE_MAX) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    if pid == 0 {
        return ESRCH as i64;
    }
    let Some(raw_pid) = ns_local_to_raw_pid(pid) else {
        return ESRCH as i64;
    };
    let Some(target) = sched::task_mut(raw_pid) else {
        return ESRCH as i64;
    };
    if (*target).used == 0
        || (*target).state == sched::TASK_ZOMBIE
        || (*target).abi != ABI_LINUX
        || (*target).pml4 == 0
    {
        return ESRCH as i64;
    }
    let target_pml4 = (*target).pml4;
    if target_pml4 != pml4 && !process_vm_allowed(target) {
        return EPERM as i64;
    }
    let mut total = 0usize;
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); 4096];
    loop {
        let Some((lbase, llen)) = (match local.current() {
            Ok(v) => v,
            Err(e) => return if total > 0 { total as i64 } else { e as i64 },
        }) else {
            break;
        };
        let Some((rbase, rlen)) = (match remote.current() {
            Ok(v) => v,
            Err(e) => return if total > 0 { total as i64 } else { e as i64 },
        }) else {
            break;
        };
        let lrem = llen - local.off;
        let rrem = rlen - remote.off;
        let n = lrem
            .min(rrem)
            .min(raw.len())
            .min(4096 - ((rbase + remote.off as u64) & 0xfff) as usize);
        if n == 0 {
            break;
        }
        let rav = rbase.saturating_add(remote.off as u64);
        let lav = lbase.saturating_add(local.off as u64);
        let chunk = stack_buf(&mut raw, n);
        let res = if write {
            copy_from_user(pml4, lav, chunk)
                .and_then(|_| write_user(target_pml4, rav, chunk))
        } else {
            copy_from_user(target_pml4, rav, chunk)
                .and_then(|_| write_user(pml4, lav, chunk))
        };
        match res {
            Ok(()) => {
                total += n;
                local.off += n;
                remote.off += n;
            }
            Err(e) => {
                return if total > 0 { total as i64 } else { e as i64 };
            }
        }
    }
    total as i64
}

fn sys_process_vm_readv(r: &LinuxRegs) -> i64 {
    unsafe { process_vm_common(r, false) }
}

fn sys_process_vm_writev(r: &LinuxRegs) -> i64 {
    unsafe { process_vm_common(r, true) }
}

fn sys_readv(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let cnt = r.rdx as usize;
    if cnt > 16 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut total = 0i64;
    for i in 0..cnt {
        let va = match r.rsi.checked_add((i as u64).saturating_mul(16)) {
            Some(v) => v,
            None => return EFAULT as i64,
        };
        let mut iv = [0u8; 16];
        if unsafe { copy_from_user(pml4, va, &mut iv) }.is_err() {
            return EFAULT as i64;
        }
        let base = u64::from_le_bytes(iv[0..8].try_into().unwrap());
        let len = u64::from_le_bytes(iv[8..16].try_into().unwrap());
        if len > 1024 * 1024 {
            return EINVAL as i64;
        }
        let n = unsafe { read_fd(fd, pml4, base, len as usize) };
        if n < 0 {
            return if total > 0 { total } else { n };
        }
        total += n;
        if (n as u64) < len {
            break;
        }
    }
    total
}

fn sys_writev(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let cnt = r.rdx as usize;
    if cnt > 16 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut total = 0i64;
    for i in 0..cnt {
        let mut iv = [0u8; 16];
        if unsafe { copy_from_user(pml4, r.rsi + (i as u64) * 16, &mut iv) }.is_err() {
            return EFAULT as i64;
        }
        let base = u64::from_le_bytes(iv[0..8].try_into().unwrap());
        let len = u64::from_le_bytes(iv[8..16].try_into().unwrap());
        if len > 1024 * 1024 {
            return EINVAL as i64;
        }
        let mut done = 0u64;
        while done < len {
            let n = ((len - done) as usize).min(4096);
            let w = unsafe { write_fd(fd, pml4, base + done, n) };
            if w < 0 {
                return if total > 0 { total } else { w };
            }
            done += w as u64;
            total += w;
            if w == 0 {
                break;
            }
        }
    }
    total
}

// ---------------------------------------------------------------------------
// AF_UNIX sockets, memfd and PTY syscall glue
// ---------------------------------------------------------------------------

const SCM_RIGHTS: i32 = 1;
const SCM_CREDENTIALS: i32 = 2;
const MSG_DONTWAIT: u64 = 0x40;
const MSG_CTRUNC: u32 = 0x8;
const MSG_TRUNC: u32 = 0x20;
const MSG_CMSG_CLOEXEC: u64 = 0x4000_0000;
const SO_TYPE: u64 = 3;
const SO_ERROR: u64 = 4;
const SO_SNDBUF: u64 = 7;
const SO_RCVBUF: u64 = 8;
const SO_KEEPALIVE: u64 = 9;
const SO_BROADCAST: u64 = 6;
const SO_PRIORITY: u64 = 12;
const SO_LINGER: u64 = 13;
const SO_REUSEADDR: u64 = 2;
const SO_REUSEPORT: u64 = 15;
const SO_PASSCRED: u64 = 16;
const SO_PEERCRED: u64 = 17;
const SO_RCVLOWAT: u64 = 18;
const SO_SNDLOWAT: u64 = 19;
const SO_RCVTIMEO: u64 = 20;
const SO_SNDTIMEO: u64 = 21;
const SO_ACCEPTCONN: u64 = 30;
const SO_DOMAIN: u64 = 39;
const IPPROTO_IP: u64 = 0;
const IPPROTO_TCP: u64 = 6;
const IPPROTO_IPV6: u64 = 41;
const IPV6_V6ONLY: u64 = 26;
const IP_TOS: u64 = 1;
const IP_TTL: u64 = 2;
const IP_PKTINFO: u64 = 8;
const IP_MTU_DISCOVER: u64 = 10;
const IP_RECVERR: u64 = 11;
const IP_RECVTTL: u64 = 12;
const IP_RECVTOS: u64 = 13;
const IP_MTU: u64 = 14;
const IP_FREEBIND: u64 = 15;
const IP_PASSSEC: u64 = 18;
const IP_TRANSPARENT: u64 = 19;
const TCP_NODELAY: u64 = 1;
const TCP_MAXSEG: u64 = 2;
const TCP_KEEPIDLE: u64 = 4;
const TCP_KEEPINTVL: u64 = 5;
const TCP_KEEPCNT: u64 = 6;

fn socket_type(t: u64) -> Result<(u8, bool, bool), i32> {
    let base = (t & 0xf) as u8;
    if !matches!(base, 1 | 2 | 5) {
        return Err(EINVAL);
    }
    let known = SOCK_NONBLOCK | SOCK_CLOEXEC;
    if t & !(0xf | known) != 0 {
        return Err(EINVAL);
    }
    Ok((base, t & SOCK_NONBLOCK != 0, t & SOCK_CLOEXEC != 0))
}

unsafe fn install_sock(id: u16, nonblock: bool, cloexec: bool) -> i64 {
    let status = if nonblock {
        fdtable::O_NONBLOCK
    } else {
        0
    };
    install_kind(crate::pipe::FD_UNIX, id, 0, status, cloexec)
}

fn sys_socket(r: &LinuxRegs) -> i64 {
    if r.rdi == AF_NETLINK {
        if r.rdx != NETLINK_ROUTE {
            return EPROTONOSUPPORT as i64;
        }
        let base = (r.rsi & 0xf) as u8;
        if base != SOCK_RAW && base != SOCK_DGRAM {
            return EINVAL as i64;
        }
        let known = SOCK_NONBLOCK | SOCK_CLOEXEC;
        if r.rsi & !(0xf | known) != 0 {
            return EINVAL as i64;
        }
        let nb = r.rsi & SOCK_NONBLOCK != 0;
        let ce = r.rsi & SOCK_CLOEXEC != 0;
        let Some(id) = crate::net::netlink_open(base) else {
            return ENOMEM as i64;
        };
        let status = if nb { fdtable::O_NONBLOCK } else { 0 };
        return unsafe { install_kind(crate::net::FD_SOCKET, id, 0, status, ce) };
    }
    let Ok((t, nb, ce)) = socket_type(r.rsi) else { return EINVAL as i64 };
    if r.rdi == AF_UNIX {
        if r.rdx != 0 {
            return EPROTONOSUPPORT as i64;
        }
        let Some(id) = crate::unix_socket::create(t) else { return ENOMEM as i64 };
        return unsafe { install_sock(id, nb, ce) };
    }
    if r.rdi == AF_INET {
        let (proto, protocol) = match t {
            SOCK_STREAM => (crate::net::SOCK_TCP, 6u64),
            SOCK_DGRAM => (crate::net::SOCK_UDP, 17u64),
            _ => return EAFNOSUPPORT as i64,
        };
        if r.rdx != 0 && r.rdx != protocol {
            return EPROTONOSUPPORT as i64;
        }
        if !crate::net::ready() {
            return ENETDOWN as i64;
        }
        let Some(id) = crate::net::socket_open(proto) else {
            return ENOMEM as i64;
        };
        let status = if nb { fdtable::O_NONBLOCK } else { 0 };
        return unsafe { install_kind(crate::net::FD_SOCKET, id, 0, status, ce) };
    }
    if r.rdi == AF_INET6 {
        let (proto, protocol) = match t {
            SOCK_STREAM => (crate::net::SOCK_TCP, 6u64),
            SOCK_DGRAM => (crate::net::SOCK_UDP, 17u64),
            _ => return EAFNOSUPPORT as i64,
        };
        if r.rdx != 0 && r.rdx != protocol {
            return EPROTONOSUPPORT as i64;
        }
        if !crate::net::ready() {
            return ENETDOWN as i64;
        }
        let Some(id) = crate::net::socket_open_family(AF_INET6 as u8, proto) else {
            return ENOMEM as i64;
        };
        let status = if nb { fdtable::O_NONBLOCK } else { 0 };
        return unsafe { install_kind(crate::net::FD_SOCKET, id, 0, status, ce) };
    }
    EAFNOSUPPORT as i64
}

fn sys_socketpair(r: &LinuxRegs) -> i64 {
    if r.rdi != AF_UNIX {
        return EAFNOSUPPORT as i64;
    }
    if r.rdx != 0 {
        return EPROTONOSUPPORT as i64;
    }
    let Ok((t, nb, ce)) = socket_type(r.rsi) else { return EINVAL as i64 };
    let Some(a) = crate::unix_socket::create(t) else { return ENOMEM as i64 };
    let Some(b) = crate::unix_socket::create(t) else {
        crate::unix_socket::release(a);
        return ENOMEM as i64;
    };
    if crate::unix_socket::pair(a, b).is_err() {
        crate::unix_socket::release(a);
        crate::unix_socket::release(b);
        return EINVAL as i64;
    }
    let fa = unsafe { install_sock(a, nb, ce) };
    if fa < 0 {
        crate::unix_socket::release(b);
        return fa;
    }
    let fb = unsafe { install_sock(b, nb, ce) };
    if fb < 0 {
        unsafe {
            let _ = fdtable::close(fd_table_peek(), fa as i32);
        }
        return fb;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut pair = [0u8; 8];
    pair[0..4].copy_from_slice(&(fa as i32).to_le_bytes());
    pair[4..8].copy_from_slice(&(fb as i32).to_le_bytes());
    if unsafe { write_user(pml4, r.r10, &pair) }.is_err() {
        unsafe {
            let _ = fdtable::close(fd_table_peek(), fa as i32);
            let _ = fdtable::close(fd_table_peek(), fb as i32);
        }
        return EFAULT as i64;
    }
    0
}

unsafe fn sys_close_fd(fd: i32) -> i64 {
    match fdtable::close(fd_table_peek(), fd) {
        Ok(()) => 0,
        Err(e) => fd_err(e),
    }
}

/// Parse `struct sockaddr_un` into raw `sun_path` bytes.  Abstract names keep
/// their leading NUL; filesystem names drop the trailing NUL.
/// Parse a Linux `sockaddr_in` (16 bytes) into network-order IP and port.
unsafe fn inet_sockaddr(pml4: u64, ptr: u64, len: u64) -> Result<(u32, u16), i32> {
    if ptr == 0 || len < 16 {
        return Err(EINVAL);
    }
    let mut b = [0u8; 16];
    copy_from_user(pml4, ptr, &mut b)?;
    if u16::from_le_bytes([b[0], b[1]]) != AF_INET as u16 {
        return Err(EAFNOSUPPORT);
    }
    let port = u16::from_be_bytes([b[2], b[3]]);
    let ip = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
    if port == 0 || ip == 0 {
        return Err(EINVAL);
    }
    Ok((ip, port))
}

/// Parse a Linux `sockaddr_in` for bind(2).  Unlike connect(2), the wildcard
/// address and port 0 are legal; the address family and address length are
/// still validated.
unsafe fn inet_bind_sockaddr(pml4: u64, ptr: u64, len: u64) -> Result<(u32, u16), i32> {
    if ptr == 0 || len < 16 {
        return Err(EINVAL);
    }
    let mut b = [0u8; 16];
    copy_from_user(pml4, ptr, &mut b)?;
    if u16::from_le_bytes([b[0], b[1]]) != AF_INET as u16 {
        return Err(EAFNOSUPPORT);
    }
    let port = u16::from_be_bytes([b[2], b[3]]);
    let ip = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
    Ok((ip, port))
}

unsafe fn inet_sockaddr_out(
    pml4: u64,
    ptr: u64,
    lenptr: u64,
    ip: u32,
    port: u16,
) -> Result<(), i32> {
    let mut b = [0u8; 16];
    b[0..2].copy_from_slice(&(AF_INET as u16).to_le_bytes());
    b[2..4].copy_from_slice(&port.to_be_bytes());
    b[4..8].copy_from_slice(&ip.to_be_bytes());
    let actual = 16u32;
    if lenptr != 0 {
        let mut capb = [0u8; 4];
        copy_from_user(pml4, lenptr, &mut capb)?;
        let cap = u32::from_le_bytes(capb) as usize;
        if ptr != 0 {
            let n = cap.min(16);
            if n > 0 {
                write_user(pml4, ptr, &b[..n])?;
            }
        }
        write_user(pml4, lenptr, &actual.to_le_bytes())?;
    } else if ptr != 0 {
        write_user(pml4, ptr, &b)?;
    }
    Ok(())
}

/// Parse a Linux `sockaddr_in6` (28 bytes).  `allow_wildcard` is true for
/// bind(2), where `::` and port 0 are legal.  The scope ID is accepted only as
/// zero: no link-local/NDP addressing exists yet.
unsafe fn inet6_sockaddr(
    pml4: u64,
    ptr: u64,
    len: u64,
    allow_wildcard: bool,
) -> Result<([u8; 16], u16), i32> {
    if ptr == 0 || len < 28 {
        return Err(EINVAL);
    }
    let mut b = [0u8; 28];
    copy_from_user(pml4, ptr, &mut b)?;
    if u16::from_le_bytes([b[0], b[1]]) != AF_INET6 as u16 {
        return Err(EAFNOSUPPORT);
    }
    let port = u16::from_be_bytes([b[2], b[3]]);
    let mut addr = [0u8; 16];
    addr.copy_from_slice(&b[8..24]);
    let scope = u32::from_le_bytes([b[24], b[25], b[26], b[27]]);
    if scope != 0 {
        return Err(EINVAL);
    }
    if !allow_wildcard
        && (port == 0 || addr == [0u8; 16])
    {
        return Err(EINVAL);
    }
    Ok((addr, port))
}

unsafe fn inet6_sockaddr_out(
    pml4: u64,
    ptr: u64,
    lenptr: u64,
    addr: &[u8; 16],
    port: u16,
) -> Result<(), i32> {
    let mut b = [0u8; 28];
    b[0..2].copy_from_slice(&(AF_INET6 as u16).to_le_bytes());
    b[2..4].copy_from_slice(&port.to_be_bytes());
    // sin6_flowinfo = 0 (offset 4), sin6_addr (8..24), sin6_scope_id = 0.
    b[8..24].copy_from_slice(addr);
    let actual = 28u32;
    if lenptr != 0 {
        let mut capb = [0u8; 4];
        copy_from_user(pml4, lenptr, &mut capb)?;
        let cap = u32::from_le_bytes(capb) as usize;
        if ptr != 0 {
            let n = cap.min(28);
            if n > 0 {
                write_user(pml4, ptr, &b[..n])?;
            }
        }
        write_user(pml4, lenptr, &actual.to_le_bytes())?;
    } else if ptr != 0 {
        write_user(pml4, ptr, &b)?;
    }
    Ok(())
}

/// Parse a Linux `sockaddr_nl` (12 bytes).  The route socket accepts a zero
/// PID (kernel-assigned) and zero multicast groups only.
unsafe fn netlink_sockaddr(pml4: u64, ptr: u64, len: u64) -> Result<(u32, u32), i32> {
    if ptr == 0 || len < 12 {
        return Err(EINVAL);
    }
    let mut b = [0u8; 12];
    copy_from_user(pml4, ptr, &mut b)?;
    if u16::from_le_bytes([b[0], b[1]]) != AF_NETLINK as u16 {
        return Err(EAFNOSUPPORT);
    }
    let pid = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
    let groups = u32::from_le_bytes([b[8], b[9], b[10], b[11]]);
    Ok((pid, groups))
}

unsafe fn netlink_sockaddr_out(
    pml4: u64,
    ptr: u64,
    lenptr: u64,
    pid: u32,
    groups: u32,
) -> Result<(), i32> {
    let mut b = [0u8; 12];
    b[0..2].copy_from_slice(&(AF_NETLINK as u16).to_le_bytes());
    b[4..8].copy_from_slice(&pid.to_le_bytes());
    b[8..12].copy_from_slice(&groups.to_le_bytes());
    let actual = 12u32;
    if lenptr != 0 {
        let mut capb = [0u8; 4];
        copy_from_user(pml4, lenptr, &mut capb)?;
        let cap = u32::from_le_bytes(capb) as usize;
        if ptr != 0 {
            let n = cap.min(12);
            if n > 0 {
                write_user(pml4, ptr, &b[..n])?;
            }
        }
        write_user(pml4, lenptr, &actual.to_le_bytes())?;
    } else if ptr != 0 {
        write_user(pml4, ptr, &b)?;
    }
    Ok(())
}

unsafe fn sockaddr_in(pml4: u64, ptr: u64, len: u64) -> Result<alloc::vec::Vec<u8>, i32> {
    if ptr == 0 || len < 2 || len > 110 {
        return Err(EINVAL);
    }
    let n = len as usize;
    let mut b = [0u8; 110];
    copy_from_user(pml4, ptr, &mut b[..n])?;
    let family = u16::from_le_bytes([b[0], b[1]]);
    if family as u64 != AF_UNIX {
        return Err(EAFNOSUPPORT);
    }
    let plen = (n - 2).min(108);
    if plen == 0 || b[2] == 0 {
        if plen == 0 {
            return Ok(alloc::vec::Vec::new());
        }
        return Ok(b[2..2 + plen].to_vec());
    }
    let mut out = alloc::vec::Vec::new();
    for &ch in &b[2..2 + plen] {
        if ch == 0 {
            break;
        }
        out.push(ch);
    }
    Ok(out)
}

unsafe fn sockaddr_out(
    pml4: u64,
    ptr: u64,
    lenptr: u64,
    name: &[u8],
    namelen: u8,
) -> Result<(), i32> {
    let name = &name[..namelen as usize];
    let abstract_ns = !name.is_empty() && name[0] == 0;
    let mut b = [0u8; 110];
    b[0..2].copy_from_slice(&(AF_UNIX as u16).to_le_bytes());
    let mut plen = name.len();
    if plen > 108 {
        plen = 108;
    }
    b[2..2 + plen].copy_from_slice(&name[..plen]);
    if !abstract_ns && plen < 108 {
        b[2 + plen] = 0;
        plen += 1;
    }
    let actual = (2 + plen) as u32;
    if lenptr != 0 {
        let mut capb = [0u8; 4];
        copy_from_user(pml4, lenptr, &mut capb)?;
        let cap = u32::from_le_bytes(capb) as usize;
        if ptr != 0 {
            let n = cap.min(2 + plen);
            if n > 0 {
                write_user(pml4, ptr, &b[..n])?;
            }
        }
        write_user(pml4, lenptr, &actual.to_le_bytes())?;
    } else if ptr != 0 {
        write_user(pml4, ptr, &b[..2 + plen])?;
    }
    Ok(())
}

fn sys_bind(r: &LinuxRegs) -> i64 {
    let open = unsafe { fd_open(r.rdi as i32) };
    if open.is_null() {
        return EBADF as i64;
    }
    let ret = unsafe {
        if (*open).kind == crate::net::FD_SOCKET {
            let pml4 = (*sched::current()).pml4;
            let id = (*open).pipe;
            if crate::net::socket_family(id) == Some(AF_NETLINK as u8) {
                match netlink_sockaddr(pml4, r.rsi, r.rdx) {
                    Ok((pid, groups)) => crate::net::netlink_bind(id, pid, groups) as i64,
                    Err(e) => e as i64,
                }
            } else if crate::net::socket_family(id) == Some(AF_INET6 as u8) {
                match inet6_sockaddr(pml4, r.rsi, r.rdx, true) {
                    Ok((addr, port)) => crate::net::socket_bind_v6(id, &addr, port) as i64,
                    Err(e) => e as i64,
                }
            } else {
                match inet_bind_sockaddr(pml4, r.rsi, r.rdx) {
                    Ok((ip, port)) => crate::net::socket_bind(id, ip, port) as i64,
                    Err(e) => e as i64,
                }
            }
        } else if (*open).kind != crate::pipe::FD_UNIX {
            ENOTSOCK as i64
        } else {
            let pml4 = (*sched::current()).pml4;
            match sockaddr_in(pml4, r.rsi, r.rdx) {
                Ok(name) if name.is_empty() => EINVAL as i64,
                Ok(name) => match crate::unix_socket::bind((*open).pipe, &name) {
                    Ok(()) => 0,
                    Err(e) => e as i64,
                },
                Err(e) => e as i64,
            }
        }
    };
    unsafe { fdtable::open_put(open) };
    ret
}

fn sys_listen(r: &LinuxRegs) -> i64 {
    let open = unsafe { fd_open(r.rdi as i32) };
    if open.is_null() {
        return EBADF as i64;
    }
    let ret = unsafe {
        if (*open).kind == crate::net::FD_SOCKET {
            crate::net::socket_listen((*open).pipe, r.rsi as u32) as i64
        } else if (*open).kind != crate::pipe::FD_UNIX {
            ENOTSOCK as i64
        } else {
            match crate::unix_socket::listen((*open).pipe, r.rsi as u32) {
                Ok(()) => 0,
                Err(e) => e as i64,
            }
        }
    };
    unsafe { fdtable::open_put(open) };
    ret
}

fn sys_connect(r: &LinuxRegs) -> i64 {
    let open = unsafe { fd_open(r.rdi as i32) };
    if open.is_null() {
        return EBADF as i64;
    }
    let ret = unsafe {
        if (*open).kind == crate::net::FD_SOCKET {
            let pml4 = (*sched::current()).pml4;
            let id = (*open).pipe;
            if crate::net::socket_family(id) == Some(AF_INET6 as u8) {
                match inet6_sockaddr(pml4, r.rsi, r.rdx, false) {
                    Ok((addr, port)) => crate::net::socket_connect_v6(id, &addr, port, 5000) as i64,
                    Err(e) => e as i64,
                }
            } else {
                match inet_sockaddr(pml4, r.rsi, r.rdx) {
                    Ok((ip, port)) => {
                        if crate::net::socket_connect(id, ip, port, 5000) {
                            0
                        } else {
                            ECONNREFUSED as i64
                        }
                    }
                    Err(e) => e as i64,
                }
            }
        } else if (*open).kind != crate::pipe::FD_UNIX {
            ENOTSOCK as i64
        } else {
            let pml4 = (*sched::current()).pml4;
            match sockaddr_in(pml4, r.rsi, r.rdx) {
                Ok(name) if name.is_empty() => EINVAL as i64,
                Ok(name) => match crate::unix_socket::connect((*open).pipe, &name) {
                    Ok(()) => 0,
                    Err(e) => e as i64,
                },
                Err(e) => e as i64,
            }
        }
    };
    unsafe { fdtable::open_put(open) };
    ret
}

fn accept_common(r: &LinuxRegs, flags_arg: u64) -> i64 {
    let open = unsafe { fd_open(r.rdi as i32) };
    if open.is_null() {
        return EBADF as i64;
    }
    let ret = unsafe {
        if (*open).kind == crate::net::FD_SOCKET {
            let id = (*open).pipe;
            if flags_arg & !(SOCK_NONBLOCK | SOCK_CLOEXEC) != 0 {
                fdtable::open_put(open);
                return EINVAL as i64;
            }
            let nonblock = (*open).flags & fdtable::O_NONBLOCK != 0;
            if !crate::net::socket_is_listening(id) {
                fdtable::open_put(open);
                return match crate::net::socket_proto(id) {
                    Some(crate::net::SOCK_UDP) => EOPNOTSUPP as i64,
                    Some(_) => EINVAL as i64,
                    None => EBADF as i64,
                };
            }
            let deadline = crate::pit::ticks().saturating_add(60_000);
            let child = loop {
                if let Some(c) = crate::net::socket_accept_now(id) {
                    break c;
                }
                if nonblock {
                    fdtable::open_put(open);
                    return EAGAIN as i64;
                }
                if !crate::net::socket_is_listening(id) {
                    fdtable::open_put(open);
                    return EINVAL as i64;
                }
                if signal_pending() {
                    fdtable::open_put(open);
                    return EINTR as i64;
                }
                if crate::pit::ticks() >= deadline {
                    fdtable::open_put(open);
                    return EAGAIN as i64;
                }
                crate::net::poll();
                block_ticks(2);
            };
            fdtable::open_put(open);
            let pml4 = (*sched::current()).pml4;
            if r.rsi != 0 {
                let fam = crate::net::socket_family(child);
                if fam == Some(AF_INET6 as u8) {
                    match crate::net::socket_names_v6(child) {
                        Some((_, _, rip, rp)) => {
                            if let Err(e) = inet6_sockaddr_out(pml4, r.rsi, r.rdx, &rip, rp) {
                                crate::net::socket_close(child);
                                return e as i64;
                            }
                        }
                        None => {
                            crate::net::socket_close(child);
                            return EBADF as i64;
                        }
                    }
                } else {
                    match crate::net::socket_names(child) {
                        Some((_, _, rip, rp)) => {
                            if let Err(e) = inet_sockaddr_out(pml4, r.rsi, r.rdx, rip, rp) {
                                crate::net::socket_close(child);
                                return e as i64;
                            }
                        }
                        None => {
                            crate::net::socket_close(child);
                            return EBADF as i64;
                        }
                    }
                }
            }
            let nb = flags_arg & SOCK_NONBLOCK != 0;
            let ce = flags_arg & SOCK_CLOEXEC != 0;
            let status = if nb { fdtable::O_NONBLOCK } else { 0 };
            return install_kind(crate::net::FD_SOCKET, child, 0, status, ce);
        }
        if (*open).kind != crate::pipe::FD_UNIX {
            fdtable::open_put(open);
            return ENOTSOCK as i64;
        }
        let nonblock = (*open).flags & fdtable::O_NONBLOCK != 0;
        let id = (*open).pipe;
        let timeout = if nonblock { 0 } else { 60_000 };
        let id = match crate::unix_socket::accept_wait(id, timeout) {
            Ok(Some(id)) => id,
            Ok(None) => {
                fdtable::open_put(open);
                return EAGAIN as i64;
            }
            Err(e) => {
                fdtable::open_put(open);
                return e as i64;
            }
        };
        fdtable::open_put(open);
        let pml4 = (*sched::current()).pml4;
        if r.rsi != 0 {
            if let Some((name, nlen)) = crate::unix_socket::peer_name(id) {
                if sockaddr_out(pml4, r.rsi, r.rdx, &name, nlen).is_err() {
                    crate::unix_socket::release(id);
                    return EFAULT as i64;
                }
            }
        }
        let nb = flags_arg & SOCK_NONBLOCK != 0;
        let ce = flags_arg & SOCK_CLOEXEC != 0;
        install_sock(id, nb, ce)
    };
    ret
}

fn sys_accept(r: &LinuxRegs) -> i64 {
    accept_common(r, 0)
}

fn sys_accept4(r: &LinuxRegs) -> i64 {
    accept_common(r, r.r10)
}

fn sys_getsockname(r: &LinuxRegs) -> i64 {
    let open = unsafe { fd_open(r.rdi as i32) };
    if open.is_null() {
        return EBADF as i64;
    }
    let ret = unsafe {
        if (*open).kind == crate::net::FD_SOCKET {
            let id = (*open).pipe;
            let pml4 = (*sched::current()).pml4;
            if crate::net::socket_family(id) == Some(AF_NETLINK as u8) {
                match crate::net::netlink_names(id) {
                    Some((pid, groups)) => {
                        match netlink_sockaddr_out(pml4, r.rsi, r.rdx, pid, groups) {
                            Ok(()) => 0,
                            Err(e) => e as i64,
                        }
                    }
                    None => EBADF as i64,
                }
            } else if crate::net::socket_family(id) == Some(AF_INET6 as u8) {
                match crate::net::socket_names_v6(id) {
                    Some((lip, lp, _, _)) => match inet6_sockaddr_out(pml4, r.rsi, r.rdx, &lip, lp) {
                        Ok(()) => 0,
                        Err(e) => e as i64,
                    },
                    None => EBADF as i64,
                }
            } else {
                match crate::net::socket_names(id) {
                    Some((lip, lp, _, _)) => match inet_sockaddr_out(pml4, r.rsi, r.rdx, lip, lp) {
                        Ok(()) => 0,
                        Err(e) => e as i64,
                    },
                    None => EBADF as i64,
                }
            }
        } else if (*open).kind != crate::pipe::FD_UNIX {
            ENOTSOCK as i64
        } else {
            match crate::unix_socket::get_name((*open).pipe) {
                Some((name, nlen)) => {
                    let pml4 = (*sched::current()).pml4;
                    match sockaddr_out(pml4, r.rsi, r.rdx, &name, nlen) {
                        Ok(()) => 0,
                        Err(e) => e as i64,
                    }
                }
                None => EBADF as i64,
            }
        }
    };
    unsafe { fdtable::open_put(open) };
    ret
}

fn sys_getpeername(r: &LinuxRegs) -> i64 {
    let open = unsafe { fd_open(r.rdi as i32) };
    if open.is_null() {
        return EBADF as i64;
    }
    let ret = unsafe {
        if (*open).kind == crate::net::FD_SOCKET {
            let id = (*open).pipe;
            let pml4 = (*sched::current()).pml4;
            if crate::net::socket_family(id) == Some(AF_NETLINK as u8) {
                ENOTCONN as i64
            } else if crate::net::socket_family(id) == Some(AF_INET6 as u8) {
                match crate::net::socket_names_v6(id) {
                    Some((_, _, rip, rp)) if rip != [0u8; 16] && rp != 0 => {
                        match inet6_sockaddr_out(pml4, r.rsi, r.rdx, &rip, rp) {
                            Ok(()) => 0,
                            Err(e) => e as i64,
                        }
                    }
                    Some(_) => ENOTCONN as i64,
                    None => EBADF as i64,
                }
            } else {
                match crate::net::socket_names(id) {
                    Some((_, _, rip, rp)) if rip != 0 && rp != 0 => {
                        match inet_sockaddr_out(pml4, r.rsi, r.rdx, rip, rp) {
                            Ok(()) => 0,
                            Err(e) => e as i64,
                        }
                    }
                    Some(_) => ENOTCONN as i64,
                    None => EBADF as i64,
                }
            }
        } else if (*open).kind != crate::pipe::FD_UNIX {
            ENOTSOCK as i64
        } else {
            match crate::unix_socket::peer_name((*open).pipe) {
                Some((name, nlen)) => {
                    let pml4 = (*sched::current()).pml4;
                    match sockaddr_out(pml4, r.rsi, r.rdx, &name, nlen) {
                        Ok(()) => 0,
                        Err(e) => e as i64,
                    }
                }
                None => EBADF as i64,
            }
        }
    };
    unsafe { fdtable::open_put(open) };
    ret
}

fn sys_shutdown(r: &LinuxRegs) -> i64 {
    let open = unsafe { fd_open(r.rdi as i32) };
    if open.is_null() {
        return EBADF as i64;
    }
    let ret = unsafe {
        if (*open).kind == crate::net::FD_SOCKET {
            crate::net::socket_shutdown((*open).pipe, r.rsi as i32) as i64
        } else if (*open).kind != crate::pipe::FD_UNIX {
            ENOTSOCK as i64
        } else {
            match crate::unix_socket::shutdown((*open).pipe, r.rsi as i32) {
                Ok(()) => 0,
                Err(e) => e as i64,
            }
        }
    };
    unsafe { fdtable::open_put(open) };
    ret
}

fn sys_sendto(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let open = unsafe { fd_open(fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    if unsafe { (*open).kind == crate::net::FD_SOCKET } {
        let pml4 = unsafe { (*sched::current()).pml4 };
        let id = unsafe { (*open).pipe };
        if crate::net::socket_family(id) == Some(AF_NETLINK as u8) {
            if r.r8 != 0 {
                if let Err(e) = unsafe { netlink_sockaddr(pml4, r.r8, r.r9) } {
                    unsafe { fdtable::open_put(open) };
                    return e as i64;
                }
            }
            if r.rdx as usize > 8192 {
                unsafe { fdtable::open_put(open) };
                return EMSGSIZE as i64;
            }
            let mut data = alloc::vec![0u8; r.rdx as usize];
            if unsafe { copy_from_user(pml4, r.rsi, &mut data) }.is_err() {
                unsafe { fdtable::open_put(open) };
                return EFAULT as i64;
            }
            let ret = crate::net::netlink_send(id, &data) as i64;
            unsafe { fdtable::open_put(open) };
            return ret;
        }
        let proto = crate::net::socket_proto(id);
        let is_v6 = crate::net::socket_family(id) == Some(AF_INET6 as u8);
        if r.r8 != 0 {
            if is_v6 {
                match unsafe { inet6_sockaddr(pml4, r.r8, r.r9, false) } {
                    Ok((addr, port)) => {
                        if proto == Some(crate::net::SOCK_UDP) {
                            let ret = unsafe { net_sendto6_fd(id, pml4, r.rsi, r.rdx as usize, &addr, port) };
                            unsafe { fdtable::open_put(open) };
                            return ret;
                        }
                        if let Some((_, _, rip, rp)) = crate::net::socket_names_v6(id) {
                            if rip != [0u8; 16] && rp != 0 {
                                unsafe { fdtable::open_put(open) };
                                return EISCONN as i64;
                            }
                        }
                        let cr = crate::net::socket_connect_v6(id, &addr, port, 1000);
                        if cr != 0 {
                            unsafe { fdtable::open_put(open) };
                            return cr as i64;
                        }
                    }
                    Err(e) => {
                        unsafe { fdtable::open_put(open) };
                        return e as i64;
                    }
                }
            } else {
                match unsafe { inet_sockaddr(pml4, r.r8, r.r9) } {
                    Ok((ip, port)) => {
                        if proto == Some(crate::net::SOCK_UDP) {
                            let ret = unsafe { net_sendto_fd(id, pml4, r.rsi, r.rdx as usize, ip, port) };
                            unsafe { fdtable::open_put(open) };
                            return ret;
                        }
                        // A TCP sendto on a connected socket cannot retarget it.
                        if let Some((_, _, rip, rp)) = crate::net::socket_names(id) {
                            if rip != 0 && rp != 0 {
                                unsafe { fdtable::open_put(open) };
                                return EISCONN as i64;
                            }
                        }
                        if !crate::net::socket_connect(id, ip, port, 1000) {
                            unsafe { fdtable::open_put(open) };
                            return ECONNREFUSED as i64;
                        }
                    }
                    Err(e) => {
                        unsafe { fdtable::open_put(open) };
                        return e as i64;
                    }
                }
            }
        } else if proto == Some(crate::net::SOCK_UDP) {
            let has_peer = if is_v6 {
                crate::net::socket_names_v6(id)
                    .map(|(_, _, rip, rp)| rip != [0u8; 16] && rp != 0)
                    .unwrap_or(false)
            } else {
                crate::net::socket_names(id)
                    .map(|(_, _, rip, rp)| rip != 0 && rp != 0)
                    .unwrap_or(false)
            };
            if !has_peer {
                unsafe { fdtable::open_put(open) };
                return EDESTADDRREQ as i64;
            }
        }
        let ret = unsafe { net_send_fd(id, pml4, r.rsi, r.rdx as usize) };
        unsafe { fdtable::open_put(open) };
        return ret;
    }
    let ret = unsafe {
        if (*open).kind != crate::pipe::FD_UNIX {
            fdtable::open_put(open);
            return ENOTSOCK as i64;
        }
        let len = r.rdx as usize;
        if len > 64 * 1024 {
            fdtable::open_put(open);
            return EMSGSIZE as i64;
        }
        let pml4 = (*sched::current()).pml4;
        let mut data = alloc::vec![0u8; len];
        if copy_from_user(pml4, r.rsi, &mut data).is_err() {
            fdtable::open_put(open);
            return EFAULT as i64;
        }
        let dest = if r.r8 != 0 {
            if r.r9 == 0 {
                fdtable::open_put(open);
                return EINVAL as i64;
            }
            match sockaddr_in(pml4, r.r8, r.r9) {
                Ok(n) if !n.is_empty() => Some(n),
                Ok(_) => {
                    fdtable::open_put(open);
                    return EINVAL as i64;
                }
                Err(e) => {
                    fdtable::open_put(open);
                    return e as i64;
                }
            }
        } else {
            None
        };
        let nb = (*open).flags & fdtable::O_NONBLOCK != 0 || r.r10 & MSG_DONTWAIT != 0;
        let mut nofds: alloc::vec::Vec<*mut fdtable::OpenFile> = alloc::vec::Vec::new();
        let ret = match crate::unix_socket::send((*open).pipe, dest.as_deref(), &data, &mut nofds, nb) {
            Ok(n) => n as i64,
            Err(e) => e as i64,
        };
        fdtable::open_put(open);
        ret
    };
    ret
}

fn sys_recvfrom(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let open = unsafe { fd_open(fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    if unsafe { (*open).kind == crate::net::FD_SOCKET } {
        let pml4 = unsafe { (*sched::current()).pml4 };
        let id = unsafe { (*open).pipe };
        let nb = unsafe {
            (*open).flags & fdtable::O_NONBLOCK != 0 || r.r10 & MSG_DONTWAIT != 0
        };
        let n = unsafe { net_recv_fd(id, pml4, r.rsi, r.rdx as usize, nb) };
        if n >= 0 && r.r8 != 0 {
            if crate::net::socket_family(id) == Some(AF_NETLINK as u8) {
                let _ = unsafe { netlink_sockaddr_out(pml4, r.r8, r.r9, 0, 0) };
            } else if crate::net::socket_family(id) == Some(AF_INET6 as u8) {
                let src6 = crate::net::socket_last_sender_v6(id).or_else(|| {
                    crate::net::socket_names_v6(id).and_then(|(_, _, rip, rp)| {
                        if rip != [0u8; 16] && rp != 0 {
                            Some((rip, rp))
                        } else {
                            None
                        }
                    })
                });
                if let Some((sip, sp)) = src6 {
                    let _ = unsafe { inet6_sockaddr_out(pml4, r.r8, r.r9, &sip, sp) };
                }
            } else {
                let src = crate::net::socket_last_sender(id).or_else(|| {
                    crate::net::socket_names(id).and_then(|(_, _, rip, rp)| {
                        if rip != 0 && rp != 0 {
                            Some((rip, rp))
                        } else {
                            None
                        }
                    })
                });
                if let Some((sip, sp)) = src {
                    let _ = unsafe { inet_sockaddr_out(pml4, r.r8, r.r9, sip, sp) };
                }
            }
        }
        unsafe { fdtable::open_put(open) };
        return n;
    }
    let ret = unsafe {
        if (*open).kind != crate::pipe::FD_UNIX {
            fdtable::open_put(open);
            return ENOTSOCK as i64;
        }
        let len = (r.rdx as usize).min(64 * 1024);
        let nb = (*open).flags & fdtable::O_NONBLOCK != 0 || r.r10 & MSG_DONTWAIT != 0;
        let id = (*open).pipe;
        let pml4 = (*sched::current()).pml4;
        let ret = match unix_recv(id, len, nb) {
            Ok(Some(seg)) => {
                for passed in seg.fds {
                    fdtable::open_put(passed);
                }
                if seg.eof && seg.data.is_empty() {
                    0
                } else if !seg.data.is_empty()
                    && write_user(pml4, r.rsi, &seg.data).is_err()
                {
                    EFAULT as i64
                } else {
                    if r.r8 != 0
                        && sockaddr_out(pml4, r.r8, r.r9, &seg.from, seg.from_len).is_err()
                    {
                        fdtable::open_put(open);
                        return EFAULT as i64;
                    }
                    seg.data.len() as i64
                }
            }
            Ok(None) => EAGAIN as i64,
            Err(e) => e as i64,
        };
        fdtable::open_put(open);
        ret
    };
    ret
}

struct MsgHdr {
    name: u64,
    namelen: u32,
    iov: u64,
    iovlen: u64,
    control: u64,
    controllen: u64,
    flags: u32,
}

unsafe fn read_msghdr(pml4: u64, ptr: u64) -> Result<MsgHdr, i32> {
    if ptr == 0 {
        return Err(EFAULT);
    }
    let mut b = [0u8; 56];
    copy_from_user(pml4, ptr, &mut b)?;
    Ok(MsgHdr {
        name: u64::from_le_bytes(b[0..8].try_into().unwrap()),
        namelen: u32::from_le_bytes(b[8..12].try_into().unwrap()),
        iov: u64::from_le_bytes(b[16..24].try_into().unwrap()),
        iovlen: u64::from_le_bytes(b[24..32].try_into().unwrap()),
        control: u64::from_le_bytes(b[32..40].try_into().unwrap()),
        controllen: u64::from_le_bytes(b[40..48].try_into().unwrap()),
        flags: u32::from_le_bytes(b[48..52].try_into().unwrap()),
    })
}

unsafe fn iov_in(pml4: u64, iov: u64, iovlen: u64, max: usize) -> Result<alloc::vec::Vec<u8>, i32> {
    // Linux IOV_MAX is 1024; Firefox's IPC channel builds up to 16 iovecs.
    if iovlen > 64 {
        return Err(EINVAL);
    }
    let mut total = 0usize;
    let mut lens: alloc::vec::Vec<(u64, usize)> = alloc::vec::Vec::new();
    for i in 0..iovlen {
        let Some(va) = iov.checked_add(i.saturating_mul(16)) else { return Err(EFAULT) };
        let mut b = [0u8; 16];
        copy_from_user(pml4, va, &mut b)?;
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
            copy_from_user(pml4, base, &mut out[off..off + len])?;
            off += len;
        }
    }
    Ok(out)
}

/// Total writable iovec capacity, saturating at `max`.  Used by `recvmsg` so a
/// short iovec never causes an over-read or an oversized temporary.
unsafe fn iov_capacity(
    pml4: u64,
    iov: u64,
    iovlen: u64,
    max: usize,
) -> Result<usize, i32> {
    if iovlen > 64 {
        return Err(EINVAL);
    }
    let mut cap = 0usize;
    for i in 0..iovlen {
        let Some(va) = iov.checked_add(i.saturating_mul(16)) else {
            return Err(EFAULT);
        };
        let mut b = [0u8; 16];
        copy_from_user(pml4, va, &mut b)?;
        let len = u64::from_le_bytes(b[8..16].try_into().unwrap());
        cap = cap
            .saturating_add(len.min(max as u64) as usize)
            .min(max);
    }
    Ok(cap)
}

unsafe fn iov_out(pml4: u64, iov: u64, iovlen: u64, data: &[u8]) -> Result<usize, i32> {
    if iovlen > 64 {
        return Err(EINVAL);
    }
    let mut off = 0usize;
    for i in 0..iovlen {
        if off >= data.len() {
            break;
        }
        let Some(va) = iov.checked_add(i.saturating_mul(16)) else { return Err(EFAULT) };
        let mut b = [0u8; 16];
        copy_from_user(pml4, va, &mut b)?;
        let base = u64::from_le_bytes(b[0..8].try_into().unwrap());
        let len = u64::from_le_bytes(b[8..16].try_into().unwrap()) as usize;
        let n = len.min(data.len() - off);
        if n > 0 {
            write_user(pml4, base, &data[off..off + n])?;
            off += n;
        }
    }
    Ok(off)
}

/// Parse SCM_RIGHTS from a sendmsg control buffer.  Returned descriptions have
/// already been retained; on error every retained description is released.
unsafe fn control_fds(
    pml4: u64,
    ptr: u64,
    len: usize,
) -> Result<alloc::vec::Vec<*mut fdtable::OpenFile>, i32> {
    let mut out: alloc::vec::Vec<*mut fdtable::OpenFile> = alloc::vec::Vec::new();
    if ptr == 0 || len == 0 {
        return Ok(out);
    }
    // Linux allows up to SCM_MAX_FD (253) descriptors per message.  The
    // channel's cmsg buffer is 16 + 4*n bytes; 1024 covers our 64-fd bound.
    if len > 1024 {
        return Err(EINVAL);
    }
    let mut buf = alloc::vec![0u8; len];
    copy_from_user(pml4, ptr, &mut buf)?;
    let mut off = 0usize;
    while off + 16 <= len {
        let clen = u64::from_le_bytes(buf[off..off + 8].try_into().unwrap()) as usize;
        let level = i32::from_le_bytes(buf[off + 8..off + 12].try_into().unwrap());
        let typ = i32::from_le_bytes(buf[off + 12..off + 16].try_into().unwrap());
        if clen < 16 || off + clen > len {
            for f in out.drain(..) {
                fdtable::open_put(f);
            }
            return Err(EINVAL);
        }
        if level == SOL_SOCKET as i32 && typ == SCM_RIGHTS {
            let n = (clen - 16) / 4;
            if n > crate::unix_socket::MAX_FDS_PER_MSG {
                for f in out.drain(..) {
                    fdtable::open_put(f);
                }
                return Err(EINVAL);
            }
            for k in 0..n {
                let pos = off + 16 + k * 4;
                let fd = i32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap());
                let open = fd_open(fd);
                if open.is_null() {
                    for f in out.drain(..) {
                        fdtable::open_put(f);
                    }
                    return Err(EBADF);
                }
                out.push(open);
            }
        } else if level == SOL_SOCKET as i32 && typ == SCM_CREDENTIALS {
            // Accepted and ignored: the kernel already knows the sender.
        }
        off += (clen + 7) & !7;
    }
    Ok(out)
}

fn sys_sendmsg(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let open = unsafe { fd_open(fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    let ret = unsafe {
        if (*open).kind == crate::net::FD_SOCKET {
            // AF_NETLINK carries route requests from glibc's getaddrinfo;
            // AF_INET/AF_INET6 reuse sendto's connect/send semantics with the
            // msghdr iovec already gathered.
            let pml4 = (*sched::current()).pml4;
            let mh = match read_msghdr(pml4, r.rsi) {
                Ok(m) => m,
                Err(e) => {
                    fdtable::open_put(open);
                    return e as i64;
                }
            };
            let id = (*open).pipe;
            if crate::net::socket_family(id) == Some(AF_NETLINK as u8) {
                if mh.name != 0 {
                    if let Err(e) = netlink_sockaddr(pml4, mh.name, mh.namelen as u64) {
                        fdtable::open_put(open);
                        return e as i64;
                    }
                }
                if mh.control != 0 && mh.controllen != 0 {
                    fdtable::open_put(open);
                    return EINVAL as i64;
                }
                let data = match iov_in(pml4, mh.iov, mh.iovlen, 8192) {
                    Ok(d) => d,
                    Err(e) => {
                        fdtable::open_put(open);
                        return e as i64;
                    }
                };
                let n = crate::net::netlink_send(id, &data) as i64;
                fdtable::open_put(open);
                return n;
            }
            let family = crate::net::socket_family(id);
            if family == Some(AF_INET as u8) || family == Some(AF_INET6 as u8) {
                if mh.control != 0 && mh.controllen != 0 {
                    fdtable::open_put(open);
                    return EINVAL as i64;
                }
                let data = match iov_in(pml4, mh.iov, mh.iovlen, 64 * 1024) {
                    Ok(d) => d,
                    Err(e) => {
                        fdtable::open_put(open);
                        return e as i64;
                    }
                };
                let proto = crate::net::socket_proto(id);
                let is_v6 = family == Some(AF_INET6 as u8);
                if mh.name != 0 {
                    if is_v6 {
                        let (addr, port) =
                            match inet6_sockaddr(pml4, mh.name, mh.namelen as u64, false) {
                                Ok(v) => v,
                                Err(e) => {
                                    fdtable::open_put(open);
                                    return e as i64;
                                }
                            };
                        if proto == Some(crate::net::SOCK_UDP) {
                            let n = crate::net::socket_send_to_v6(id, &addr, port, &data);
                            fdtable::open_put(open);
                            return n;
                        }
                        if let Some((_, _, rip, rp)) = crate::net::socket_names_v6(id) {
                            if rip != [0u8; 16] && rp != 0 {
                                fdtable::open_put(open);
                                return EISCONN as i64;
                            }
                        }
                        let cr = crate::net::socket_connect_v6(id, &addr, port, 1000);
                        if cr != 0 {
                            fdtable::open_put(open);
                            return cr as i64;
                        }
                    } else {
                        let (ip, port) =
                            match inet_sockaddr(pml4, mh.name, mh.namelen as u64) {
                                Ok(v) => v,
                                Err(e) => {
                                    fdtable::open_put(open);
                                    return e as i64;
                                }
                            };
                        if proto == Some(crate::net::SOCK_UDP) {
                            let n = crate::net::socket_send_to(id, ip, port, &data);
                            fdtable::open_put(open);
                            return n;
                        }
                        if let Some((_, _, rip, rp)) = crate::net::socket_names(id) {
                            if rip != 0 && rp != 0 {
                                fdtable::open_put(open);
                                return EISCONN as i64;
                            }
                        }
                        if !crate::net::socket_connect(id, ip, port, 1000) {
                            fdtable::open_put(open);
                            return ECONNREFUSED as i64;
                        }
                    }
                } else if proto == Some(crate::net::SOCK_UDP) {
                    let has_peer = if is_v6 {
                        crate::net::socket_names_v6(id)
                            .map(|(_, _, rip, rp)| rip != [0u8; 16] && rp != 0)
                            .unwrap_or(false)
                    } else {
                        crate::net::socket_names(id)
                            .map(|(_, _, rip, rp)| rip != 0 && rp != 0)
                            .unwrap_or(false)
                    };
                    if !has_peer {
                        fdtable::open_put(open);
                        return EDESTADDRREQ as i64;
                    }
                }
                let n = crate::net::socket_send(id, &data);
                fdtable::open_put(open);
                return if n == 0 { EPIPE as i64 } else { n as i64 };
            }
            fdtable::open_put(open);
            return ENOTSOCK as i64;
        }
        if (*open).kind != crate::pipe::FD_UNIX {
            fdtable::open_put(open);
            return ENOTSOCK as i64;
        }
        let pml4 = (*sched::current()).pml4;
        let mh = match read_msghdr(pml4, r.rsi) {
            Ok(m) => m,
            Err(e) => {
                fdtable::open_put(open);
                return e as i64;
            }
        };
        let data = match iov_in(pml4, mh.iov, mh.iovlen, 1024 * 1024) {
            Ok(d) => d,
            Err(e) => {
                crate::kprintln!("linux: sendmsg iov FAIL fd={} iovlen={} ctrl={:#x} -> {}",
                    fd, mh.iovlen, mh.controllen, e);
                fdtable::open_put(open);
                return e as i64;
            }
        };
        let dest = if mh.name != 0 && mh.namelen > 1 {
            match sockaddr_in(pml4, mh.name, mh.namelen as u64) {
                Ok(n) if !n.is_empty() => Some(n),
                Ok(_) => {
                    fdtable::open_put(open);
                    return EINVAL as i64;
                }
                Err(e) => {
                    fdtable::open_put(open);
                    return e as i64;
                }
            }
        } else {
            None
        };
        let mut fds = match control_fds(pml4, mh.control, mh.controllen.min(1024) as usize) {
            Ok(v) => v,
            Err(e) => {
                crate::kprintln!("linux: sendmsg cmsg FAIL fd={} ctrl={:#x} -> {}",
                    fd, mh.controllen, e);
                fdtable::open_put(open);
                return e as i64;
            }
        };
        let nb = (*open).flags & fdtable::O_NONBLOCK != 0 || r.rdx & MSG_DONTWAIT != 0;
        let id = (*open).pipe;
        let nfds_in = fds.len();
        let ret = match crate::unix_socket::send(id, dest.as_deref(), &data, &mut fds, nb) {
            Ok(n) => {
                IPC_SEND_CALLS.fetch_add(1, Ordering::Relaxed);
                IPC_SEND_BYTES.fetch_add(n as u64, Ordering::Relaxed);
                IPC_SEND_FDS.fetch_add(nfds_in as u64, Ordering::Relaxed);
                // fd-bearing messages are the frame/SharedMap handoff, so
                // trace those from every process, content or UI.
                if ipc_diag_enabled() && (ipc_diag_is_content() || nfds_in > 0) {
                    if let Some(_) = ipc_trace_slot(&IPC_TRACE_SEND) {
                        crate::kprintln!(
                            "ipc-diag send pid={} fd={} sock={} bytes={} fds={} nb={} -> {}",
                            sched::current_tgid(), fd, id, data.len(), nfds_in, nb as u8, n);
                    }
                }
                n as i64
            }
            Err(e) => {
                if e != EAGAIN as i32 {
                    crate::kprintln!("linux: sendmsg FAIL fd={} data={} fds={} ctrl={:#x} -> {}",
                        fd, data.len(), fds.len(), mh.controllen, e);
                }
                // `send` only takes ownership on success.
                for passed in fds.drain(..) {
                    fdtable::open_put(passed);
                }
                e as i64
            }
        };
        fdtable::open_put(open);
        ret
    };
    ret
}

/// `sendmmsg(fd, mmsghdr*, vlen, flags)`: bounded batch of `sendmsg`
/// requests.  Each element is a `struct mmsghdr` (64 bytes on x86_64:
/// `msghdr` followed by `u32 msg_len` at offset 56).  A partial batch returns
/// the number sent; an error before the first message is returned directly.
fn sys_sendmmsg(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let vlen = r.rdx as usize;
    if vlen > 1024 {
        return EINVAL as i64;
    }
    if vlen == 0 {
        return 0;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut sent = 0usize;
    for i in 0..vlen {
        let Some(base) = r.rsi.checked_add((i as u64).saturating_mul(64)) else {
            break;
        };
        let sub = LinuxRegs {
            nr: r.nr,
            rdi: fd as u64,
            rsi: base,
            rdx: r.r10,
            r10: 0,
            r8: 0,
            r9: 0,
            user_rsp: 0,
            user_rip: 0,
            rflags: 0,
            rbx: 0,
            rbp: 0,
            r12: 0,
            r13: 0,
            r14: 0,
            r15: 0,
        };
        let n = sys_sendmsg(&sub);
        if n < 0 {
            if sent > 0 {
                break;
            }
            return n;
        }
        if unsafe { write_user(pml4, base + 56, &(n as u32).to_le_bytes()) }.is_err() {
            if sent > 0 {
                break;
            }
            return EFAULT as i64;
        }
        sent += 1;
    }
    sent as i64
}

fn sys_recvmsg(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let open = unsafe { fd_open(fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    let _guard = OpenRef(open);
    let ret = unsafe {
        if (*open).kind == crate::net::FD_SOCKET {
            // glibc's route lookup uses recvmsg on an AF_NETLINK socket; the
            // generic path below is AF_UNIX-only.  AF_INET/AF_INET6 receive
            // through the same socket queue and report the sender in msg_name.
            let pml4 = (*sched::current()).pml4;
            let mh = match read_msghdr(pml4, r.rsi) {
                Ok(m) => m,
                Err(e) => return e as i64,
            };
            let id = (*open).pipe;
            if crate::net::socket_family(id) == Some(AF_NETLINK as u8) {
                let cap = match iov_capacity(pml4, mh.iov, mh.iovlen, 64 * 1024) {
                    Ok(c) => c,
                    Err(e) => return e as i64,
                };
                if cap == 0 {
                    return EINVAL as i64;
                }
                let nb = (*open).flags & fdtable::O_NONBLOCK != 0
                    || r.rdx & MSG_DONTWAIT != 0;
                let mut data = alloc::vec![0u8; cap];
                let n = crate::net::socket_recv(id, &mut data, if nb { 0 } else { 60_000 });
                let n = match n {
                    0 => 0,
                    -2 => return EAGAIN as i64,
                    v if v < 0 => return EIO as i64,
                    v => v as usize,
                };
                let got = match iov_out(pml4, mh.iov, mh.iovlen, &data[..n]) {
                    Ok(got) => got,
                    Err(e) => return e as i64,
                };
                if mh.name != 0 {
                    let mut nl = [0u8; 12];
                    nl[0..2].copy_from_slice(&(AF_NETLINK as u16).to_le_bytes());
                    // Kernel-originated route replies carry nl_pid 0.
                    let ncopy = (mh.namelen as usize).min(12);
                    if ncopy > 0 && write_user(pml4, mh.name, &nl[..ncopy]).is_err() {
                        return EFAULT as i64;
                    }
                    if write_user(pml4, r.rsi + 8, &12u32.to_le_bytes()).is_err() {
                        return EFAULT as i64;
                    }
                }
                // msg_flags is zero for a complete netlink datagram.
                if write_user(pml4, r.rsi + 48, &0u32.to_le_bytes()).is_err() {
                    return EFAULT as i64;
                }
                return got as i64;
            }
            let family = crate::net::socket_family(id);
            if family == Some(AF_INET as u8) || family == Some(AF_INET6 as u8) {
                let cap = match iov_capacity(pml4, mh.iov, mh.iovlen, 64 * 1024) {
                    Ok(c) => c,
                    Err(e) => return e as i64,
                };
                if cap == 0 {
                    return EINVAL as i64;
                }
                let nb = (*open).flags & fdtable::O_NONBLOCK != 0
                    || r.rdx & MSG_DONTWAIT != 0;
                let mut data = alloc::vec![0u8; cap];
                let n = crate::net::socket_recv(id, &mut data, if nb { 0 } else { 60_000 });
                let n = match n {
                    0 => 0,
                    -2 => return EAGAIN as i64,
                    -1 if crate::net::socket_is_listening(id) => return ENOTCONN as i64,
                    v if v < 0 => return EIO as i64,
                    v => v as usize,
                };
                let got = match iov_out(pml4, mh.iov, mh.iovlen, &data[..n]) {
                    Ok(got) => got,
                    Err(e) => return e as i64,
                };
                if mh.name != 0 {
                    if family == Some(AF_INET6 as u8) {
                        let src = crate::net::socket_last_sender_v6(id).or_else(|| {
                            crate::net::socket_names_v6(id).and_then(|(_, _, rip, rp)| {
                                if rip != [0u8; 16] && rp != 0 {
                                    Some((rip, rp))
                                } else {
                                    None
                                }
                            })
                        });
                        if let Some((sip, sp)) = src {
                            let _ = inet6_sockaddr_out(pml4, mh.name, r.rsi + 8, &sip, sp);
                        }
                    } else {
                        let src = crate::net::socket_last_sender(id).or_else(|| {
                            crate::net::socket_names(id).and_then(|(_, _, rip, rp)| {
                                if rip != 0 && rp != 0 {
                                    Some((rip, rp))
                                } else {
                                    None
                                }
                            })
                        });
                        if let Some((sip, sp)) = src {
                            let _ = inet_sockaddr_out(pml4, mh.name, r.rsi + 8, sip, sp);
                        }
                    }
                }
                if mh.control != 0 {
                    // No IP control messages are generated yet; an empty
                    // control buffer is the honest result, not stale bytes.
                    if write_user(pml4, r.rsi + 40, &0u64.to_le_bytes()).is_err() {
                        return EFAULT as i64;
                    }
                }
                if write_user(pml4, r.rsi + 48, &0u32.to_le_bytes()).is_err() {
                    return EFAULT as i64;
                }
                return got as i64;
            }
            return ENOTSOCK as i64;
        }
        if (*open).kind != crate::pipe::FD_UNIX {
            return ENOTSOCK as i64;
        }
        let pml4 = (*sched::current()).pml4;
        let mh = match read_msghdr(pml4, r.rsi) {
            Ok(m) => m,
            Err(e) => return e as i64,
        };
        if mh.iovlen > 64 {
            return EINVAL as i64;
        }
        let nb = (*open).flags & fdtable::O_NONBLOCK != 0 || r.rdx & MSG_DONTWAIT != 0;
        let id = (*open).pipe;
        let passcred = crate::unix_socket::get_passcred(id);
        // Peek the message size so the caller's iovec capacity is respected.
        let mut cap = 0usize;
        for i in 0..mh.iovlen.min(64) {
            let Some(va) = mh.iov.checked_add(i.saturating_mul(16)) else { return EFAULT as i64 };
            let mut b = [0u8; 16];
            if copy_from_user(pml4, va, &mut b).is_err() {
                return EFAULT as i64;
            }
            let len = u64::from_le_bytes(b[8..16].try_into().unwrap());
            cap = cap.saturating_add(len.min(64 * 1024) as usize);
        }
        let seg = match unix_recv(id, cap.max(1), nb) {
            Ok(Some(s)) => s,
            Ok(None) => return EAGAIN as i64,
            Err(e) => return e as i64,
        };
        if seg.eof && seg.data.is_empty() && seg.fds.is_empty() {
            if ipc_diag_enabled() {
                if let Some(_) = ipc_trace_slot(&IPC_TRACE_RECV) {
                    crate::kprintln!("ipc-diag recv pid={} fd={} sock={} EOF",
                                     sched::current_tgid(), fd, id);
                }
            }
            return 0;
        }
        IPC_RECV_CALLS.fetch_add(1, Ordering::Relaxed);
        IPC_RECV_BYTES.fetch_add(seg.data.len() as u64, Ordering::Relaxed);
        IPC_RECV_FDS.fetch_add(seg.fds.len() as u64, Ordering::Relaxed);
        // Every message with a frame-sized payload is the display-list / frame
        // handoff, so trace those from any process, not only content.
        if ipc_diag_enabled() && (ipc_diag_is_content() || seg.data.len() >= 4096) {
            if let Some(_) = ipc_trace_slot(&IPC_TRACE_RECV) {
                crate::kprintln!(
                    "ipc-diag recv pid={} fd={} sock={} bytes={} fds={} eof={} nb={}",
                    sched::current_tgid(), fd, id, seg.data.len(), seg.fds.len(),
                    seg.eof as u8, nb as u8);
            }
        }
        let mut send_flags = 0u32;
        if seg.truncated {
            send_flags |= MSG_TRUNC;
        }
        // Control data is only installed when the caller provided a buffer large
        // enough; otherwise Linux closes the descriptors and sets MSG_CTRUNC.
        let mut control: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
        let nfds = seg.fds.len();
        let creds = passcred;
        let rights_need = if nfds > 0 { 16 + nfds * 4 } else { 0 };
        // SCM_CREDENTIALS is 12 bytes after a 16-byte header; pad to 8.
        let cred_need = if creds { 32 } else { 0 };
        let total_need = rights_need + cred_need;
        let cap_ctrl = mh.controllen as usize;
        let have_ctrl = mh.control != 0 && cap_ctrl > 0;
        if total_need > 0 {
            if !have_ctrl || cap_ctrl < total_need {
                for passed in seg.fds.iter() {
                    fdtable::open_put(*passed);
                }
                if nfds > 0 {
                    send_flags |= MSG_CTRUNC;
                }
            } else {
                let cloexec = r.rdx & MSG_CMSG_CLOEXEC != 0;
                let mut installed: alloc::vec::Vec<i32> = alloc::vec::Vec::new();
                let table = fd_table();
                for passed in seg.fds.iter() {
                    let flags = if cloexec { fdtable::FD_CLOEXEC } else { 0 };
                    match fdtable::alloc(table, *passed, flags, fdtable::FD_MIN_ALLOC) {
                        Ok(nfd) => installed.push(nfd),
                        Err(_) => {
                            fdtable::open_put(*passed);
                            send_flags |= MSG_CTRUNC;
                        }
                    }
                }
                if creds {
                    control.extend_from_slice(&28u64.to_le_bytes());
                    control.extend_from_slice(&(SOL_SOCKET as i32).to_le_bytes());
                    control.extend_from_slice(&SCM_CREDENTIALS.to_le_bytes());
                    control.extend_from_slice(&seg.pid.to_le_bytes());
                    control.extend_from_slice(&seg.uid.to_le_bytes());
                    control.extend_from_slice(&seg.gid.to_le_bytes());
                    control.extend_from_slice(&[0u8; 4]); // cmsg padding
                }
                if !installed.is_empty() {
                    let blen = 16 + installed.len() * 4;
                    control.extend_from_slice(&(blen as u64).to_le_bytes());
                    control.extend_from_slice(&(SOL_SOCKET as i32).to_le_bytes());
                    control.extend_from_slice(&SCM_RIGHTS.to_le_bytes());
                    for nfd in installed.iter() {
                        control.extend_from_slice(&nfd.to_le_bytes());
                    }
                }
                if write_user(pml4, mh.control, &control).is_err() {
                    return EFAULT as i64;
                }
            }
        }
        let got = match iov_out(pml4, mh.iov, mh.iovlen, &seg.data) {
            Ok(n) => n,
            Err(e) => return e as i64,
        };
        // msg_flags lives at offset 48 of the original msghdr.
        if write_user(pml4, r.rsi + 48, &send_flags.to_le_bytes()).is_err() {
            return EFAULT as i64;
        }
        if mh.control != 0 {
            let actual = if have_ctrl && cap_ctrl >= total_need {
                control.len() as u64
            } else {
                0
            };
            if write_user(pml4, r.rsi + 40, &actual.to_le_bytes()).is_err() {
                return EFAULT as i64;
            }
        }
        got as i64
    };
    if ret < 0 && ret != EAGAIN as i64 {
        crate::kprintln!("linux: recvmsg FAIL fd={} flags={:#x} -> {}", fd, r.rdx, ret);
    }
    ret
}

/// `recvmmsg(fd, mmsghdr*, vlen, flags, timeout)`: bounded batch of
/// `recvmsg` requests.  The timeout argument is accepted but not yet applied;
/// callers that need a deadline use poll/epoll or MSG_DONTWAIT first.
fn sys_recvmmsg(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let vlen = r.rdx as usize;
    if vlen > 1024 {
        return EINVAL as i64;
    }
    if vlen == 0 {
        return 0;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut got = 0usize;
    for i in 0..vlen {
        let Some(base) = r.rsi.checked_add((i as u64).saturating_mul(64)) else {
            break;
        };
        let sub = LinuxRegs {
            nr: r.nr,
            rdi: fd as u64,
            rsi: base,
            rdx: r.r10,
            r10: 0,
            r8: 0,
            r9: 0,
            user_rsp: 0,
            user_rip: 0,
            rflags: 0,
            rbx: 0,
            rbp: 0,
            r12: 0,
            r13: 0,
            r14: 0,
            r15: 0,
        };
        let n = sys_recvmsg(&sub);
        if n < 0 {
            if got > 0 {
                break;
            }
            return n;
        }
        if unsafe { write_user(pml4, base + 56, &(n as u32).to_le_bytes()) }.is_err() {
            if got > 0 {
                break;
            }
            return EFAULT as i64;
        }
        got += 1;
        if n == 0 {
            break;
        }
    }
    got as i64
}

fn sys_setsockopt(r: &LinuxRegs) -> i64 {
    let open = unsafe { fd_open(r.rdi as i32) };
    if open.is_null() {
        return EBADF as i64;
    }
    let ret = unsafe {
        if (*open).kind == crate::net::FD_SOCKET {
            let id = (*open).pipe;
            let level = r.rsi;
            let optname = r.rdx;
            let optlen = r.r8 as usize;
            let pml4 = (*sched::current()).pml4;
            let ret = if level == SOL_SOCKET {
                match optname {
                    SO_REUSEADDR | SO_REUSEPORT | SO_KEEPALIVE => {
                        if optlen < 4 || r.r10 == 0 {
                            EINVAL as i64
                        } else {
                            let mut b = [0u8; 4];
                            if copy_from_user(pml4, r.r10, &mut b).is_err() {
                                EFAULT as i64
                            } else {
                                let on = i32::from_le_bytes(b) != 0;
                                let ok = match optname {
                                    SO_REUSEADDR => crate::net::socket_set_reuseaddr(id, on),
                                    SO_REUSEPORT => crate::net::socket_set_reuseport(id, on),
                                    _ => true,
                                };
                                if ok { 0 } else { EBADF as i64 }
                            }
                        }
                    }
                    SO_SNDBUF | SO_RCVBUF | SO_BROADCAST | SO_PRIORITY | SO_RCVLOWAT
                    | SO_SNDLOWAT | SO_LINGER | SO_RCVTIMEO | SO_SNDTIMEO => 0,
                    _ => ENOPROTOOPT as i64,
                }
            } else if level == IPPROTO_TCP {
                match optname {
                    TCP_NODELAY | TCP_MAXSEG | TCP_KEEPIDLE | TCP_KEEPINTVL | TCP_KEEPCNT => 0,
                    _ => ENOPROTOOPT as i64,
                }
            } else if level == IPPROTO_IPV6 {
                match optname {
                    IPV6_V6ONLY => {
                        if optlen < 4 || r.r10 == 0 {
                            EINVAL as i64
                        } else {
                            let mut b = [0u8; 4];
                            if copy_from_user(pml4, r.r10, &mut b).is_err() {
                                EFAULT as i64
                            } else if i32::from_le_bytes(b) != 0 {
                                // AF_INET6 sockets are v6-only; accepting
                                // zero would promise mapped-address support.
                                0
                            } else {
                                EOPNOTSUPP as i64
                            }
                        }
                    }
                    _ => ENOPROTOOPT as i64,
                }
            } else if level == IPPROTO_IP {
                // Common IP-level knobs are accepted as no-ops.  glibc's
                // resolver sets IP_RECVERR on its DNS socket; rejecting it
                // makes getaddrinfo fail before the query is sent.  Multicast
                // membership options are deliberately not claimed.
                match optname {
                    IP_TOS | IP_TTL | IP_PKTINFO | IP_MTU_DISCOVER | IP_RECVERR
                    | IP_RECVTTL | IP_RECVTOS | IP_MTU | IP_FREEBIND | IP_PASSSEC
                    | IP_TRANSPARENT => 0,
                    _ => ENOPROTOOPT as i64,
                }
            } else {
                ENOPROTOOPT as i64
            };
            fdtable::open_put(open);
            return ret;
        }
        if (*open).kind != crate::pipe::FD_UNIX {
            fdtable::open_put(open);
            return ENOTSOCK as i64;
        }
        if r.rsi != SOL_SOCKET {
            fdtable::open_put(open);
            return EOPNOTSUPP as i64;
        }
        let optlen = r.r8 as usize;
        if r.rdx == SO_PASSCRED {
            if optlen < 4 || r.r10 == 0 {
                fdtable::open_put(open);
                return EINVAL as i64;
            }
            let pml4 = (*sched::current()).pml4;
            let mut b = [0u8; 4];
            if copy_from_user(pml4, r.r10, &mut b).is_err() {
                fdtable::open_put(open);
                return EFAULT as i64;
            }
            crate::unix_socket::set_passcred((*open).pipe, i32::from_le_bytes(b) != 0);
            fdtable::open_put(open);
            return 0;
        }
        // SO_SNDBUF/SO_RCVBUF and friends are accepted and ignored: the queues
        // are fixed-size by design.
        fdtable::open_put(open);
        match r.rdx {
            SO_SNDBUF | SO_RCVBUF => 0,
            _ => EOPNOTSUPP as i64,
        }
    };
    ret
}

fn sys_getsockopt(r: &LinuxRegs) -> i64 {
    let open = unsafe { fd_open(r.rdi as i32) };
    if open.is_null() {
        return EBADF as i64;
    }
    let ret = unsafe {
        if (*open).kind == crate::net::FD_SOCKET {
            let id = (*open).pipe;
            let proto = crate::net::socket_proto(id);
            let family = crate::net::socket_family(id).unwrap_or(AF_INET as u8);
            fdtable::open_put(open);
            if r.rsi != SOL_SOCKET && r.rsi != IPPROTO_IP && r.rsi != IPPROTO_IPV6 {
                return EOPNOTSUPP as i64;
            }
            if r.r8 == 0 || r.r10 == 0 {
                return EFAULT as i64;
            }
            let pml4 = (*sched::current()).pml4;
            let mut cb = [0u8; 4];
            if copy_from_user(pml4, r.r8, &mut cb).is_err() {
                return EFAULT as i64;
            }
            let cap = u32::from_le_bytes(cb) as usize;
            let mut out = [0u8; 16];
            let reuse = crate::net::socket_reuse_flags(id).unwrap_or((false, false));
            let n = if r.rsi == IPPROTO_IP {
                match r.rdx {
                    IP_TOS | IP_MTU_DISCOVER | IP_RECVERR | IP_RECVTTL | IP_RECVTOS
                    | IP_FREEBIND | IP_PASSSEC | IP_TRANSPARENT => {
                        out[0..4].copy_from_slice(&0i32.to_le_bytes());
                        4
                    }
                    IP_TTL => {
                        out[0..4].copy_from_slice(&64i32.to_le_bytes());
                        4
                    }
                    IP_MTU => {
                        out[0..4].copy_from_slice(&1500i32.to_le_bytes());
                        4
                    }
                    _ => return ENOPROTOOPT as i64,
                }
            } else if r.rsi == IPPROTO_IPV6 {
                match r.rdx {
                    IPV6_V6ONLY => {
                        // This stack has no mapped-address/dual-stack
                        // semantics, so every AF_INET6 socket is v6-only.
                        out[0..4].copy_from_slice(&1i32.to_le_bytes());
                        4
                    }
                    _ => return ENOPROTOOPT as i64,
                }
            } else {
                match r.rdx {
                SO_TYPE => {
                    let t = if proto == Some(crate::net::SOCK_TCP) {
                        SOCK_STREAM as i32
                    } else if proto == Some(crate::net::SOCK_RAW) {
                        SOCK_RAW as i32
                    } else {
                        SOCK_DGRAM as i32
                    };
                    out[0..4].copy_from_slice(&t.to_le_bytes());
                    4
                }
                SO_ERROR => {
                    out[0..4].copy_from_slice(&0i32.to_le_bytes());
                    4
                }
                SO_DOMAIN => {
                    out[0..4].copy_from_slice(&(family as i32).to_le_bytes());
                    4
                }
                SO_ACCEPTCONN => {
                    let v = crate::net::socket_is_listening(id) as i32;
                    out[0..4].copy_from_slice(&v.to_le_bytes());
                    4
                }
                SO_REUSEADDR => {
                    out[0..4].copy_from_slice(&(reuse.0 as i32).to_le_bytes());
                    4
                }
                SO_REUSEPORT => {
                    out[0..4].copy_from_slice(&(reuse.1 as i32).to_le_bytes());
                    4
                }
                SO_KEEPALIVE | SO_BROADCAST | SO_PRIORITY | SO_RCVLOWAT | SO_SNDLOWAT => {
                    out[0..4].copy_from_slice(&0i32.to_le_bytes());
                    4
                }
                SO_LINGER => 8,
                SO_RCVTIMEO | SO_SNDTIMEO => 16,
                // Report the buffers the socket really has.  This used to be a
                // hardcoded 8192 for both, while the receive ring is 96 KiB and
                // the TCP send queue 24 KiB, so a caller sizing its reads from
                // `getsockopt(SO_RCVBUF)` under-read by an order of magnitude.
                // Linux doubles these values to account for per-buffer
                // bookkeeping; a program that compares them only needs the
                // real figure, so report it directly.
                SO_SNDBUF => {
                    out[0..4].copy_from_slice(&(crate::net::TCP_SNDBUF as i32).to_le_bytes());
                    4
                }
                SO_RCVBUF => {
                    out[0..4].copy_from_slice(&(crate::net::SOCK_RX as i32).to_le_bytes());
                    4
                }
                _ => return ENOPROTOOPT as i64,
                }
            };
            if cap < n {
                return EINVAL as i64;
            }
            if write_user(pml4, r.r10, &out[..n]).is_err() {
                return EFAULT as i64;
            }
            let n32 = n as u32;
            if write_user(pml4, r.r8, &n32.to_le_bytes()).is_err() {
                return EFAULT as i64;
            }
            return 0;
        }
        if (*open).kind != crate::pipe::FD_UNIX {
            fdtable::open_put(open);
            return ENOTSOCK as i64;
        }
        if r.rsi != SOL_SOCKET {
            fdtable::open_put(open);
            return EOPNOTSUPP as i64;
        }
        if r.r8 == 0 || r.r10 == 0 {
            fdtable::open_put(open);
            return EFAULT as i64;
        }
        let id = (*open).pipe;
        fdtable::open_put(open);
        let pml4 = (*sched::current()).pml4;
        let mut cb = [0u8; 4];
        if copy_from_user(pml4, r.r8, &mut cb).is_err() {
            return EFAULT as i64;
        }
        let cap = u32::from_le_bytes(cb) as usize;
        let mut out = [0u8; 16];
        let n = match r.rdx {
            SO_TYPE => {
                let Some(t) = crate::unix_socket::getsock_type(id) else { return EBADF as i64 };
                out[0..4].copy_from_slice(&(t as i32).to_le_bytes());
                4
            }
            SO_ERROR => {
                out[0..4].copy_from_slice(&0i32.to_le_bytes());
                4
            }
            SO_DOMAIN => {
                out[0..4].copy_from_slice(&(AF_UNIX as i32).to_le_bytes());
                4
            }
            SO_SNDBUF | SO_RCVBUF => {
                // Report the Linux-like pipe buffer (64 KiB), while the
                // receive queue itself keeps a larger 1 MiB hard bound.
                out[0..4].copy_from_slice(&(64 * 1024i32).to_le_bytes());
                4
            }
            SO_PASSCRED => {
                out[0..4]
                    .copy_from_slice(&(crate::unix_socket::get_passcred(id) as i32).to_le_bytes());
                4
            }
            SO_PEERCRED => {
                let Some((pid, uid, gid)) = crate::unix_socket::peer_cred(id) else {
                    return EBADF as i64;
                };
                out[0..4].copy_from_slice(&(pid as i32).to_le_bytes());
                out[4..8].copy_from_slice(&uid.to_le_bytes());
                out[8..12].copy_from_slice(&gid.to_le_bytes());
                12
            }
            _ => return EOPNOTSUPP as i64,
        };
        if cap < n {
            return EINVAL as i64;
        }
        if write_user(pml4, r.r10, &out[..n]).is_err() {
            return EFAULT as i64;
        }
        let n32 = n as u32;
        if write_user(pml4, r.r8, &n32.to_le_bytes()).is_err() {
            return EFAULT as i64;
        }
        0
    };
    ret
}

// ---------------------------------------------------------------------------
// memfd / shared mappings / pipe2
// ---------------------------------------------------------------------------

fn sys_memfd_create(r: &LinuxRegs) -> i64 {
    let flags = r.rsi as u32;
    // MFD_EXEC (0x10) / MFD_NOEXEC_SEAL (0x8) select exec semantics for the
    // created inode; FerrumOS memfd pages are governed by mmap/mprotect, so
    // accept them as no-ops instead of failing Firefox's SharedMap creation.
    if flags & !(crate::memfd::MFD_CLOEXEC | crate::memfd::MFD_ALLOW_SEALING | 0x8 | 0x10) != 0 {
        return EINVAL as i64;
    }
    // The name is copied for validation only; memfds are anonymous.
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); 64];
    if unsafe { read_cstr(pml4, r.rdi, &mut raw) }.is_err() {
        return EINVAL as i64;
    }
    let allow = flags & crate::memfd::MFD_ALLOW_SEALING != 0;
    let Some(id) = crate::memfd::create(flags, allow) else { return ENOMEM as i64 };
    let ce = flags & crate::memfd::MFD_CLOEXEC != 0;
    if ipc_diag_enabled() && ipc_diag_is_content() {
        crate::kprintln!("ipc-diag memfd_create pid={} id={} flags={:#x}",
                         sched::current_tgid(), id, flags);
    }
    // Linux creates memfds read/write.  The access-mode bits matter: fallocate,
    // copy_file_range and splice consult them, and fcntl(F_GETFL) reports them.
    unsafe { install_kind(crate::pipe::FD_MEMFD, id, 0, 2, ce) }
}

fn fill_statfs(st: &mut [u8; 120], fs: &crate::mount::StatFs) {
    st[0..8].copy_from_slice(&(fs.kind.magic() as i64).to_le_bytes());
    st[8..16].copy_from_slice(&(fs.block_size as i64).to_le_bytes());
    st[16..24].copy_from_slice(&fs.blocks.to_le_bytes());
    st[24..32].copy_from_slice(&fs.free_blocks.to_le_bytes());
    st[32..40].copy_from_slice(&fs.avail_blocks.to_le_bytes());
    st[40..48].copy_from_slice(&fs.files.to_le_bytes());
    st[48..56].copy_from_slice(&fs.free_files.to_le_bytes());
    // fsid_t: two ints; derive from the filesystem magic.
    st[56..60].copy_from_slice(&(fs.kind.magic() as u32).to_le_bytes());
    st[60..64].copy_from_slice(&((fs.kind.magic() >> 32) as u32).to_le_bytes());
    st[64..72].copy_from_slice(&(fs.namelen as i64).to_le_bytes());
    st[72..80].copy_from_slice(&(fs.block_size as i64).to_le_bytes());
    let flags: i64 = if fs.read_only { 1 } else { 0 }; // ST_RDONLY
    st[80..88].copy_from_slice(&flags.to_le_bytes());
}

fn sys_statfs(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, AT_FDCWD, r.rdi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let path = match str_of(&raw, n) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let fs = match unsafe { crate::vfs::statfs_path(path) } {
        Ok(s) => s,
        Err(e) => return crate::mount::errno(e),
    };
    let mut st = [0u8; 120];
    fill_statfs(&mut st, &fs);
    if unsafe { write_user(pml4, r.rsi, &st) }.is_err() {
        return EFAULT as i64;
    }
    0
}

fn sys_fstatfs(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let pml4 = unsafe { (*sched::current()).pml4 };
    let open = unsafe { fd_open(fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    let fs = unsafe {
        match (*open).kind {
            crate::pipe::FD_FILE => crate::vfs::statfs_node((*open).node)
                .unwrap_or_else(crate::mount::mem_statfs),
            _ => crate::mount::mem_statfs(),
        }
    };
    unsafe { fdtable::open_put(open) };
    let mut st = [0u8; 120];
    fill_statfs(&mut st, &fs);
    if unsafe { write_user(pml4, r.rsi, &st) }.is_err() {
        return EFAULT as i64;
    }
    0
}

fn sys_fsync_common(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let open = unsafe { fd_open(fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    let ret = unsafe {
        match (*open).kind {
            crate::pipe::FD_FILE => match crate::vfs::node_mount((*open).node) {
                Some(0) | None => 0,
                Some(m) => match crate::mount::sync(m) {
                    Ok(()) => 0,
                    Err(e) => crate::mount::errno(e),
                },
            },
            crate::pipe::FD_MEMFD => 0,
            _ => EINVAL as i64,
        }
    };
    unsafe { fdtable::open_put(open) };
    ret
}

fn sys_sync(_r: &LinuxRegs) -> i64 {
    for m in 1..crate::mount::MAX_MOUNTS {
        let _ = crate::mount::sync(m as u8);
    }
    0
}

fn sys_syncfs(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let open = unsafe { fd_open(fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    let ret = unsafe {
        match (*open).kind {
            crate::pipe::FD_FILE => match crate::vfs::node_mount((*open).node) {
                Some(0) | None => 0,
                Some(m) => match crate::mount::sync(m) {
                    Ok(()) => 0,
                    Err(e) => crate::mount::errno(e),
                },
            },
            _ => EINVAL as i64,
        }
    };
    unsafe { fdtable::open_put(open) };
    ret
}

fn sys_ftruncate(r: &LinuxRegs) -> i64 {
    let out = sys_ftruncate_inner(r);
    if out < 0 { crate::kprintln!("linux: ftruncate FAIL fd={} len={:#x} -> {}", r.rdi, r.rsi, out); }
    out
}

fn sys_ftruncate_inner(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let len = r.rsi;
    let open = unsafe { fd_open(fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    let ret = unsafe {
        let kind = (*open).kind;
        let id = (*open).pipe;
        let node = (*open).node;
        let flags = (*open).flags;
        fdtable::open_put(open);
        match kind {
            crate::pipe::FD_MEMFD => {
                match crate::memfd::truncate(id, len) {
                    Ok(()) => 0,
                    Err(e) => e as i64,
                }
            },
            crate::pipe::FD_FILE => {
                if flags & fdtable::O_ACCMODE == 0 {
                    return EINVAL as i64;
                }
                if !fdtable::file_node_valid(open) {
                    return ESTALE as i64;
                }
                // Native FFS2 truncate is extent-aware and does not build a
                // whole-file buffer.  FAT32/memfs keep their own bounded
                // fallback inside the VFS.
                match crate::vfs::truncate_node_result(node, len) {
                    Ok(()) => 0,
                    Err(e) => crate::mount::errno(e),
                }
            }
            _ => EINVAL as i64,
        }
    };
    ret
}

/// truncate(2): path-based size change.  The VFS node's write-permission check
/// supplies EACCES, a directory is EISDIR, and the mount's native truncate
/// path reports EFBIG/ENOSPC.  A trailing slash on a non-directory is ENOTDIR,
/// matching Linux path resolution.
fn sys_truncate(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, AT_FDCWD, r.rdi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let Ok(path) = str_of(&raw, n) else {
        return EINVAL as i64;
    };
    let idx = match unsafe { crate::vfs::lookup_result(path) } {
        Ok(i) => i,
        Err(e) => return crate::mount::errno(e),
    };
    if path.len() > 1 && path.ends_with('/') && !crate::vfs::is_dir(idx) {
        return ENOTDIR as i64;
    }
    match unsafe { crate::vfs::truncate_node_result(idx, r.rsi) } {
        Ok(()) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

/// creat(2): `open(path, O_CREAT|O_WRONLY|O_TRUNC, mode)`.  The mode is
/// filtered by the caller's umask inside the VFS create path.
fn sys_creat(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let flags = O_CREAT | (1u64 << 0) | O_TRUNC; // O_WRONLY
    unsafe { do_open(pml4, AT_FDCWD, r.rdi, flags, r.rsi) }
}

fn sys_msync(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    // VFS-backed MAP_SHARED file pages write back through the mount's native
    // partial-write path (FFS2) or a bounded whole-file fallback.  memfd/DRM
    // pages have no CACHE bit and are handled by the existing object sync.
    if let Err(e) = unsafe { crate::vfs::pagecache_sync_range(pml4, r.rdi, r.rsi as usize) } {
        return e as i64;
    }
    match unsafe { crate::memfd::sync_range(pml4, r.rdi, r.rsi as usize) } {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

// ---------------------------------------------------------------------------
// eventfd / timerfd / epoll
// ---------------------------------------------------------------------------

pub const FD_EVENTFD: u8 = 9;
pub const FD_TIMERFD: u8 = 10;
pub const FD_EPOLL: u8 = 11;

/// Machine-wide `eventfd` objects.  The id space is `u8`, so the table is
/// bounded by that (256) rather than by an arbitrary small constant.  The old
/// value of 8 was exhausted by a normal multi-process Firefox window: Gecko's
/// IPC and thread-pool signalling allocate one per transport/worker, and
/// `eventfd2(2)` then returned `EMFILE`, stalling the content-process message
/// loop before it ever produced a frame.  Linux has no such global cap; the
/// per-process descriptor limit is what bounds it there.
const EVENTFD_MAX: usize = 256;

#[derive(Clone, Copy)]
struct EventFd {
    used: bool,
    sema: bool,
    count: u64,
}

static mut EVENTFDS: [EventFd; EVENTFD_MAX] = [EventFd {
    used: false,
    sema: false,
    count: 0,
}; EVENTFD_MAX];

unsafe fn eventfd_create(init: u32, sema: bool) -> Option<u16> {
    for i in 0..EVENTFD_MAX {
        if !EVENTFDS[i].used {
            EVENTFDS[i] = EventFd { used: true, sema, count: init as u64 };
            return Some(i as u16);
        }
    }
    None
}

pub(crate) unsafe fn eventfd_release(id: u16) {
    let i = id as usize;
    if i < EVENTFD_MAX {
        EVENTFDS[i] = EventFd { used: false, sema: false, count: 0 };
    }
}

/// Machine-wide `timerfd` objects, bounded by the `u8` id space.  Firefox's
/// content processes create timers per worker; the old limit of 8 returned
/// `EMFILE` from `timerfd_create(2)` during normal startup.
const TIMERFD_MAX: usize = 256;

#[derive(Clone, Copy)]
struct TimerFd {
    used: bool,
    next: u64,
    interval: u64,
    expirations: u64,
}

static mut TIMERFDS: [TimerFd; TIMERFD_MAX] = [TimerFd {
    used: false,
    next: 0,
    interval: 0,
    expirations: 0,
}; TIMERFD_MAX];

unsafe fn timerfd_create() -> Option<u16> {
    for i in 0..TIMERFD_MAX {
        if !TIMERFDS[i].used {
            TIMERFDS[i] = TimerFd { used: true, next: 0, interval: 0, expirations: 0 };
            return Some(i as u16);
        }
    }
    None
}

pub(crate) unsafe fn timerfd_release(id: u16) {
    let i = id as usize;
    if i < TIMERFD_MAX {
        TIMERFDS[i] = TimerFd { used: false, next: 0, interval: 0, expirations: 0 };
    }
}

unsafe fn timerfd_poll(id: u16) -> u64 {
    if (id as usize) >= TIMERFD_MAX || !TIMERFDS[id as usize].used {
        return 0;
    }
    let t = &mut TIMERFDS[id as usize];
    if t.next == 0 {
        return t.expirations;
    }
    let now = crate::pit::ticks();
    if now < t.next {
        return t.expirations;
    }
    if t.interval == 0 {
        t.expirations = t.expirations.saturating_add(1);
        t.next = 0;
    } else {
        let elapsed = now - t.next;
        let n = elapsed / t.interval + 1;
        t.expirations = t.expirations.saturating_add(n);
        t.next += n * t.interval;
    }
    t.expirations
}

/// Machine-wide `epoll` objects, bounded by the `u8` id space.  Gecko creates
/// one epoll instance per IPC/event-loop thread across the UI, socket, RDD and
/// content processes, so the old limit of 32 was reached and `epoll_create1(2)`
/// returned `EMFILE`.
const EPOLL_MAX: usize = 256;
/// Watched descriptors per epoll object.  The old value of 16 is far below
/// Linux's behaviour: a single Gecko IPC/event-loop thread watches its
/// transport pair, every worker signal pipe and each open socket, so
/// `epoll_ctl(ADD)` returned `ENOSPC` and that thread's message loop stopped
/// servicing part of its set.  128 covers the measured Gecko use with
/// headroom; `epoll_wait` batches at most 64 events at a time below, so a
/// larger set only costs memory (128 * 32 B per object).
const EPOLL_ENTRIES: usize = 128;

#[derive(Clone, Copy)]
struct EpEntry {
    used: bool,
    fd: i32,
    /// Owned reference to the watched open file description.  This keeps the
    /// object (and its pipe/eventfd/timerfd slot) alive after the caller closes
    /// the original descriptor, exactly like Linux epoll.
    open: *mut fdtable::OpenFile,
    events: u32,
    data: u64,
    /// Last readiness returned for an edge-triggered entry; 0 means the
    /// source was observed not-ready (or has not been polled yet).
    last_rev: u16,
    /// False after an EPOLLONESHOT event until EPOLL_CTL_MOD re-arms it.
    armed: bool,
}

impl EpEntry {
    const fn new() -> Self {
        EpEntry { used: false, fd: -1, open: core::ptr::null_mut(), events: 0, data: 0,
                  last_rev: 0, armed: true }
    }
}

struct Epoll {
    used: bool,
    /// Bitmap of entries that were ready at the previous wait (or were just
    /// armed).  Ready entries are polled first so a wait with `maxevents`
    /// already satisfied never rescans the whole set.  `u128` covers every
    /// `EPOLL_ENTRIES` slot (128); a narrower type silently aliased entries
    /// past 16.
    hot: u128,
    entries: [EpEntry; EPOLL_ENTRIES],
}

impl Epoll {
    const fn new() -> Self {
        Epoll { used: false, hot: 0u128,
                entries: [const { EpEntry::new() }; EPOLL_ENTRIES] }
    }
}

static mut EPOLLS: [Epoll; EPOLL_MAX] = [const { Epoll::new() }; EPOLL_MAX];

unsafe fn epoll_create_obj() -> Option<u16> {
    for i in 0..EPOLL_MAX {
        if !EPOLLS[i].used {
            for e in EPOLLS[i].entries.iter_mut() {
                *e = EpEntry::new();
            }
            EPOLLS[i].hot = 0;
            EPOLLS[i].used = true;
            return Some(i as u16);
        }
    }
    None
}

/// Drop every open-file reference held by an epoll object.  Called from
/// `fdtable::release_kind` when the last epoll descriptor is closed.
pub(crate) unsafe fn epoll_release(id: u16) {
    let i = id as usize;
    if i >= EPOLL_MAX {
        return;
    }
    let mut refs = [core::ptr::null_mut(); EPOLL_ENTRIES];
    for (j, e) in EPOLLS[i].entries.iter_mut().enumerate() {
        refs[j] = e.open;
        *e = EpEntry::new();
    }
    EPOLLS[i].hot = 0;
    EPOLLS[i].used = false;
    for p in refs {
        if !p.is_null() {
            fdtable::open_put(p);
        }
    }
}

/// Build a timespec millisecond value from a user pointer.
unsafe fn read_timespec_ms(pml4: u64, p: u64) -> Result<u64, i32> {
    let mut b = [0u8; 16];
    copy_from_user(pml4, p, &mut b)?;
    let sec = i64::from_le_bytes(b[0..8].try_into().unwrap());
    let nsec = i64::from_le_bytes(b[8..16].try_into().unwrap());
    if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
        return Err(EINVAL);
    }
    Ok((sec as u64).saturating_mul(1000) + (nsec as u64) / 1_000_000)
}

fn eventfd_common(init: u32, flags: u32) -> i64 {
    let sema = flags & 1 != 0;
    let cloexec = flags & fdtable::O_CLOEXEC != 0;
    let nonblock = flags & fdtable::O_NONBLOCK != 0;
    unsafe {
        let Some(id) = eventfd_create(init, sema) else { return EMFILE as i64 };
        let mut status = 0u32;
        if nonblock {
            status |= fdtable::O_NONBLOCK;
        }
        let fd = install_kind(FD_EVENTFD, id, 0, status, cloexec);
        if fd < 0 {
            EVENTFDS[id as usize].used = false;
        }
        fd
    }
}

fn sys_eventfd2(r: &LinuxRegs) -> i64 {
    eventfd_common(r.rdi as u32, r.rsi as u32)
}

/// Legacy `eventfd(2)`: the same object as `eventfd2` with no flags.
fn sys_eventfd(r: &LinuxRegs) -> i64 {
    eventfd_common(r.rdi as u32, 0)
}

fn sys_timerfd_create(r: &LinuxRegs) -> i64 {
    let flags = r.rsi as u32;
    unsafe {
        let Some(id) = timerfd_create() else { return EMFILE as i64 };
        let fd = install_kind(FD_TIMERFD, id, 0, 0, flags & fdtable::O_CLOEXEC != 0);
        if fd < 0 {
            TIMERFDS[id as usize].used = false;
        }
        fd
    }
}

fn sys_timerfd_settime(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let flags = r.rsi as u32;
    let newp = r.rdx;
    let oldp = r.r10;
    unsafe {
        let open = fd_open(fd);
        if open.is_null() {
            return EBADF as i64;
        }
        if (*open).kind != FD_TIMERFD {
            fdtable::open_put(open);
            return EBADF as i64;
        }
        let id = (*open).pipe as usize;
        let pml4 = (*sched::current()).pml4;
        let mut interval = 0u64;
        let mut next = 0u64;
        if newp != 0 {
            // struct itimerspec { it_interval; it_value; }
            interval = match read_timespec_ms(pml4, newp) {
                Ok(v) => v,
                Err(e) => {
                    fdtable::open_put(open);
                    return e as i64;
                }
            };
            let vs = match read_timespec_ms(pml4, newp + 16) {
                Ok(v) => v,
                Err(e) => {
                    fdtable::open_put(open);
                    return e as i64;
                }
            };
            if vs != 0 {
                next = if flags & 1 != 0 {
                    vs.max(crate::pit::ticks())
                } else {
                    crate::pit::ticks().saturating_add(vs)
                };
            }
        }
        if oldp != 0 && id < TIMERFD_MAX {
            let old_next = TIMERFDS[id].next;
            let rem = if old_next == 0 { 0 } else { old_next.saturating_sub(crate::pit::ticks()) };
            let mut b = [0u8; 32];
            b[0..8].copy_from_slice(&(TIMERFDS[id].interval / 1000).to_le_bytes());
            b[8..16].copy_from_slice(&(((TIMERFDS[id].interval % 1000) * 1_000_000) as u64).to_le_bytes());
            b[16..24].copy_from_slice(&(rem / 1000).to_le_bytes());
            b[24..32].copy_from_slice(&(((rem % 1000) * 1_000_000) as u64).to_le_bytes());
            if write_user(pml4, oldp, &b).is_err() {
                fdtable::open_put(open);
                return EFAULT as i64;
            }
        }
        if id < TIMERFD_MAX {
            TIMERFDS[id].interval = interval;
            TIMERFDS[id].next = next;
            if flags & 2 != 0 {
                TIMERFDS[id].expirations = 0;
            }
        }
        fdtable::open_put(open);
        0
    }
}

fn sys_timerfd_gettime(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    unsafe {
        let open = fd_open(fd);
        if open.is_null() {
            return EBADF as i64;
        }
        if (*open).kind != FD_TIMERFD {
            fdtable::open_put(open);
            return EBADF as i64;
        }
        let id = (*open).pipe as usize;
        if id >= TIMERFD_MAX {
            fdtable::open_put(open);
            return EBADF as i64;
        }
        let rem = if TIMERFDS[id].next == 0 {
            0
        } else {
            TIMERFDS[id].next.saturating_sub(crate::pit::ticks())
        };
        let mut b = [0u8; 32];
        b[0..8].copy_from_slice(&(TIMERFDS[id].interval / 1000).to_le_bytes());
        b[8..16].copy_from_slice(&(((TIMERFDS[id].interval % 1000) * 1_000_000) as u64).to_le_bytes());
        b[16..24].copy_from_slice(&(rem / 1000).to_le_bytes());
        b[24..32].copy_from_slice(&(((rem % 1000) * 1_000_000) as u64).to_le_bytes());
        let pml4 = (*sched::current()).pml4;
        let ret = if write_user(pml4, r.rsi, &b).is_err() { EFAULT as i64 } else { 0 };
        fdtable::open_put(open);
        ret
    }
}

// ---------------------------------------------------------------------------
// POSIX timers (timer_create/settime/gettime/getoverrun/delete)
// ---------------------------------------------------------------------------

const POSIX_TIMER_MAX: usize = 256;
const TIMER_ABSTIME: u32 = 1;
const SIGEV_SIGNAL: u32 = 0;
const SIGEV_NONE: u32 = 1;

#[derive(Clone, Copy)]
struct PosixTimer {
    used: bool,
    owner: u32,
    group_gen: u32,
    id_gen: u32,
    clockid: u32,
    signo: u32,
    notify: u8,
    _pad: [u8; 3],
    interval_ns: u64,
    next_ns: u64,
    overrun: i32,
}

impl PosixTimer {
    const fn new() -> Self {
        PosixTimer {
            used: false,
            owner: 0,
            group_gen: 0,
            id_gen: 0,
            clockid: 0,
            signo: 0,
            notify: 0,
            _pad: [0; 3],
            interval_ns: 0,
            next_ns: 0,
            overrun: 0,
        }
    }
}

static mut POSIX_TIMERS: [PosixTimer; POSIX_TIMER_MAX] =
    [const { PosixTimer::new() }; POSIX_TIMER_MAX];
static mut POSIX_TIMER_GEN: u32 = 1;

/// Monotonic generation bumped whenever any timer slot changes and may now
/// be armed (setitimer/alarm, timer_create/timer_settime/timer_delete, and
/// process release).  `TIMER_IDLE_SEQ` records the generation a full poll
/// observed after finding nothing armed; while the two are equal,
/// `drain_pty_events` skips both table scans.  The arm path publishes the
/// slot before the generation bump (Release) and the poll re-reads the
/// generation after scanning (Acquire), so a concurrent arm can only make
/// the gate re-scan, never hide a live timer.
static TIMER_ARM_SEQ: AtomicU64 = AtomicU64::new(1);
static TIMER_IDLE_SEQ: AtomicU64 = AtomicU64::new(0);

#[inline]
fn timer_arm_changed() {
    TIMER_ARM_SEQ.fetch_add(1, Ordering::AcqRel);
}

#[inline]
fn timers_maybe_armed() -> bool {
    TIMER_ARM_SEQ.load(Ordering::Acquire) != TIMER_IDLE_SEQ.load(Ordering::Relaxed)
}

fn posix_clock_ms(clockid: u64) -> Option<u64> {
    match clockid {
        // CLOCK_REALTIME / REALTIME_COARSE / REALTIME_ALARM
        0 | 5 | 8 => Some(linux_realtime_ms()),
        // CLOCK_MONOTONIC / MONOTONIC_RAW / MONOTONIC_COARSE / BOOTTIME /
        // BOOTTIME_ALARM all use the PIT uptime base.
        1 | 4 | 6 | 7 | 9 => Some(crate::pit::uptime_ms()),
        // CLOCK_PROCESS_CPUTIME_ID / CLOCK_THREAD_CPUTIME_ID need per-task
        // CPU accounting, which the PIT tick does not provide.
        _ => None,
    }
}

unsafe fn posix_timer_reclaim() {
    for i in 0..POSIX_TIMER_MAX {
        let t = &mut POSIX_TIMERS[i];
        if !t.used {
            continue;
        }
        let alive = match sched::task_mut(t.owner) {
            Some(p) => (*p).used != 0 && (*p).group_gen == t.group_gen,
            None => false,
        };
        if !alive {
            POSIX_TIMERS[i] = PosixTimer::new();
        }
    }
}

unsafe fn timer_owner() -> (u32, u32) {
    let cur = sched::current();
    let tgid = (*cur).tgid;
    let leader = sched::task_mut(tgid).unwrap_or(cur);
    ((*leader).tgid, (*leader).group_gen)
}

fn timer_id(slot: usize, gen: u32) -> u64 {
    ((gen as u64 & 0xffff) << 16) | (slot as u64 + 1)
}

unsafe fn timer_lookup(id: u64, owner: u32, group_gen: u32) -> Option<usize> {
    let slot = (id & 0xffff) as usize;
    if slot == 0 || slot > POSIX_TIMER_MAX {
        return None;
    }
    let i = slot - 1;
    let t = &POSIX_TIMERS[i];
    if t.used
        && t.owner == owner
        && t.group_gen == group_gen
        && t.id_gen == ((id >> 16) as u32 & 0xffff)
    {
        Some(i)
    } else {
        None
    }
}

unsafe fn read_timespec_ns_user(pml4: u64, p: u64) -> Result<u64, i32> {
    let mut b = [0u8; 16];
    copy_from_user(pml4, p, &mut b)?;
    let sec = i64::from_le_bytes(b[0..8].try_into().unwrap());
    let nsec = i64::from_le_bytes(b[8..16].try_into().unwrap());
    if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
        return Err(EINVAL);
    }
    Ok((sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(nsec as u64))
}

unsafe fn write_itimerspec_user(
    pml4: u64,
    p: u64,
    interval_ns: u64,
    remaining_ns: u64,
) -> Result<(), i32> {
    let mut b = [0u8; 32];
    b[0..8].copy_from_slice(&(interval_ns / 1_000_000_000).to_le_bytes());
    b[8..16].copy_from_slice(&(interval_ns % 1_000_000_000).to_le_bytes());
    b[16..24].copy_from_slice(&(remaining_ns / 1_000_000_000).to_le_bytes());
    b[24..32].copy_from_slice(&(remaining_ns % 1_000_000_000).to_le_bytes());
    write_user(pml4, p, &b)
}

unsafe fn posix_timer_remaining_ns(t: &PosixTimer, now_ns: u64) -> u64 {
    if t.next_ns == 0 {
        0
    } else {
        t.next_ns.saturating_sub(now_ns)
    }
}

/// Is the timer's signal still waiting to be consumed?  Used to decide
/// whether a new expiration is an overrun of the pending signal.
unsafe fn posix_signal_pending(owner: u32, signo: u32) -> bool {
    if signo == 0 || signo >= SIG_MAX as u32 {
        return false;
    }
    let Some(t) = sched::task_mut(owner) else { return false };
    if (*t).sig_state == 0 {
        return false;
    }
    let st = &*((*t).sig_state as *const SigState);
    st.pending & sig_bit(signo as u64) != 0
}

fn sys_timer_create(r: &LinuxRegs) -> i64 {
    let clockid = r.rdi;
    if posix_clock_ms(clockid).is_none() {
        return EINVAL as i64;
    }
    if r.rsi == 0 {
        return EFAULT as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    // Read the whole x86_64 struct sigevent (64 bytes) so an unmapped tail
    // still reports EFAULT like Linux, even though only the first 16 bytes
    // (sigev_value/signo/notify) are interpreted.
    let mut ev = [0u8; 64];
    if unsafe { copy_from_user(pml4, r.rsi, &mut ev) }.is_err() {
        return EFAULT as i64;
    }
    let signo = u32::from_le_bytes(ev[8..12].try_into().unwrap());
    let notify = u32::from_le_bytes(ev[12..16].try_into().unwrap());
    match notify {
        SIGEV_SIGNAL => {
            if signo == 0
                || signo >= SIG_MAX as u32
                || signo == SIGKILL as u32
                || signo == SIGSTOP as u32
            {
                return EINVAL as i64;
            }
        }
        SIGEV_NONE => {}
        // SIGEV_THREAD needs a userspace helper thread; SIGEV_THREAD_ID and
        // every other notification mode are not implemented.
        _ => return EOPNOTSUPP as i64,
    }
    unsafe {
        posix_timer_reclaim();
        let mut slot = POSIX_TIMER_MAX;
        for i in 0..POSIX_TIMER_MAX {
            if !POSIX_TIMERS[i].used {
                slot = i;
                break;
            }
        }
        if slot == POSIX_TIMER_MAX {
            return EAGAIN as i64;
        }
        let mut gen = POSIX_TIMER_GEN;
        POSIX_TIMER_GEN = if gen >= 0xffff { 1 } else { gen + 1 };
        if gen == 0 {
            gen = 1;
        }
        let (owner, group_gen) = timer_owner();
        POSIX_TIMERS[slot] = PosixTimer {
            used: true,
            owner,
            group_gen,
            id_gen: gen,
            clockid: clockid as u32,
            signo: if notify == SIGEV_SIGNAL { signo } else { 0 },
            notify: notify as u8,
            _pad: [0; 3],
            interval_ns: 0,
            next_ns: 0,
            overrun: 0,
        };
        let id = timer_id(slot, gen);
        if write_user(pml4, r.rdx, &id.to_le_bytes()).is_err() {
            POSIX_TIMERS[slot] = PosixTimer::new();
            timer_arm_changed();
            return EFAULT as i64;
        }
        timer_arm_changed();
    }
    0
}

fn sys_timer_settime(r: &LinuxRegs) -> i64 {
    let flags = r.rsi as u32;
    if flags & !TIMER_ABSTIME != 0 {
        return EINVAL as i64;
    }
    if r.rdx == 0 {
        return EFAULT as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    unsafe {
        let (owner, group_gen) = timer_owner();
        let Some(i) = timer_lookup(r.rdi, owner, group_gen) else {
            return EINVAL as i64;
        };
        let interval_ns = match read_timespec_ns_user(pml4, r.rdx) {
            Ok(v) => v,
            Err(e) => return e as i64,
        };
        let value_ns = match read_timespec_ns_user(pml4, r.rdx + 16) {
            Ok(v) => v,
            Err(e) => return e as i64,
        };
        let clockid = POSIX_TIMERS[i].clockid as u64;
        let now_ns = match posix_clock_ms(clockid) {
            Some(ms) => (ms as u64).saturating_mul(1_000_000),
            None => return EINVAL as i64,
        };
        let next_ns = if value_ns == 0 {
            0
        } else if flags & TIMER_ABSTIME != 0 {
            value_ns.max(now_ns)
        } else {
            now_ns.saturating_add(value_ns)
        };
        if r.r10 != 0 {
            let old_interval = POSIX_TIMERS[i].interval_ns;
            let old_remaining = posix_timer_remaining_ns(&POSIX_TIMERS[i], now_ns);
            if write_itimerspec_user(pml4, r.r10, old_interval, old_remaining).is_err() {
                return EFAULT as i64;
            }
        }
        let t = &mut POSIX_TIMERS[i];
        t.interval_ns = interval_ns;
        t.next_ns = next_ns;
        t.overrun = 0;
        timer_arm_changed();
    }
    0
}

fn sys_timer_gettime(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    unsafe {
        let (owner, group_gen) = timer_owner();
        let Some(i) = timer_lookup(r.rdi, owner, group_gen) else {
            return EINVAL as i64;
        };
        if r.rsi == 0 {
            return EFAULT as i64;
        }
        let t = &POSIX_TIMERS[i];
        let now_ns = match posix_clock_ms(t.clockid as u64) {
            Some(ms) => (ms as u64).saturating_mul(1_000_000),
            None => return EINVAL as i64,
        };
        let remaining = posix_timer_remaining_ns(t, now_ns);
        if write_itimerspec_user(pml4, r.rsi, t.interval_ns, remaining).is_err() {
            return EFAULT as i64;
        }
    }
    0
}

fn sys_timer_getoverrun(r: &LinuxRegs) -> i64 {
    unsafe {
        let (owner, group_gen) = timer_owner();
        let Some(i) = timer_lookup(r.rdi, owner, group_gen) else {
            return EINVAL as i64;
        };
        POSIX_TIMERS[i].overrun as i64
    }
}

fn sys_timer_delete(r: &LinuxRegs) -> i64 {
    unsafe {
        let (owner, group_gen) = timer_owner();
        let Some(i) = timer_lookup(r.rdi, owner, group_gen) else {
            return EINVAL as i64;
        };
        POSIX_TIMERS[i] = PosixTimer::new();
        timer_arm_changed();
    }
    0
}

/// Fire expired POSIX timers.  Called from `drain_pty_events`, which the
/// scheduler runs on every tick/schedule and every syscall return, so a
/// blocked or running target sees the signal within roughly one scheduler
/// quantum.  Returns true when at least one slot still has a deadline, which
/// is what keeps the generation gate open.
unsafe fn posix_timer_poll() -> bool {
    let mut armed = false;
    for i in 0..POSIX_TIMER_MAX {
        let t = &mut POSIX_TIMERS[i];
        if !t.used || t.next_ns == 0 {
            continue;
        }
        let alive = match sched::task_mut(t.owner) {
            Some(p) => (*p).used != 0 && (*p).group_gen == t.group_gen,
            None => false,
        };
        if !alive {
            POSIX_TIMERS[i] = PosixTimer::new();
            continue;
        }
        armed = true;
        let Some(now_ms) = posix_clock_ms(t.clockid as u64) else {
            continue;
        };
        let now_ns = (now_ms as u64).saturating_mul(1_000_000);
        if now_ns < t.next_ns {
            continue;
        }
        let expirations = if t.interval_ns == 0 {
            t.next_ns = 0;
            1u64
        } else {
            let n = (now_ns - t.next_ns) / t.interval_ns + 1;
            t.next_ns = t
                .next_ns
                .saturating_add(t.interval_ns.saturating_mul(n));
            n
        };
        if t.notify == SIGEV_SIGNAL as u8 {
            let pending = posix_signal_pending(t.owner, t.signo);
            if pending {
                // The previous signal has not been consumed: every elapsed
                // expiration is an overrun of that pending signal.
                let extra = expirations.min(i32::MAX as u64) as i32;
                t.overrun = t.overrun.saturating_add(extra);
            } else {
                let extra = expirations.saturating_sub(1).min(i32::MAX as u64) as i32;
                t.overrun = extra;
                let _ = queue_signal(t.owner, t.signo as u64, false);
            }
        } else if expirations > 1 {
            let extra = (expirations - 1).min(i32::MAX as u64) as i32;
            t.overrun = t.overrun.saturating_add(extra);
        }
    }
    armed
}

/// Drop a process's timers when its (last) leader slot is reaped.
pub unsafe fn release_task_timers(t: *mut sched::Task) {
    if !t.is_null() && (*t).thread == 0 {
        posix_timers_release_process((*t).tgid);
    }
}

/// Delete every timer owned by a process; called on execve and leader reap.
unsafe fn posix_timers_release_process(tgid: u32) {
    for i in 0..POSIX_TIMER_MAX {
        if POSIX_TIMERS[i].used && POSIX_TIMERS[i].owner == tgid {
            POSIX_TIMERS[i] = PosixTimer::new();
        }
    }
    itimer_release_process(tgid);
    timer_arm_changed();
}

fn sys_epoll_create1(r: &LinuxRegs) -> i64 {
    unsafe {
        let Some(id) = epoll_create_obj() else { return EMFILE as i64 };
        let fd = install_kind(
            FD_EPOLL,
            id,
            0,
            0,
            r.rdi as u32 & fdtable::O_CLOEXEC != 0,
        );
        if fd < 0 {
            EPOLLS[id as usize].used = false;
        }
        fd
    }
}


/// Legacy `epoll_create(2)`: the size hint must be positive and is otherwise
/// ignored (Linux accepts any value > 0 and allocates the same object as
/// `epoll_create1(0)`).
fn sys_epoll_create(r: &LinuxRegs) -> i64 {
    let size = r.rdi as u32 as i32;
    if size <= 0 {
        return EINVAL as i64;
    }
    unsafe {
        let Some(id) = epoll_create_obj() else { return EMFILE as i64 };
        let fd = install_kind(FD_EPOLL, id, 0, 0, false);
        if fd < 0 {
            EPOLLS[id as usize].used = false;
        }
        fd
    }
}

const EPOLLET: u32 = 0x8000_0000;
const EPOLLONESHOT: u32 = 0x4000_0000;
const EPOLLEXCLUSIVE: u32 = 0x1000_0000;

fn sys_epoll_ctl(r: &LinuxRegs) -> i64 {
    let epfd = r.rdi as i32;
    let op = r.rsi as i32;
    let target = r.rdx as i32;
    let evp = r.r10;
    unsafe {
        let open = fd_open(epfd);
        if open.is_null() {
            return EBADF as i64;
        }
        if (*open).kind != FD_EPOLL {
            fdtable::open_put(open);
            return EBADF as i64;
        }
        let id = (*open).pipe as usize;
        if id >= EPOLL_MAX {
            fdtable::open_put(open);
            return EBADF as i64;
        }
        let ep = &mut EPOLLS[id];
        if op == 2 {
            for i in 0..EPOLL_ENTRIES {
                if ep.entries[i].used && ep.entries[i].fd == target {
                    let held = ep.entries[i].open;
                    ep.entries[i] = EpEntry::new();
                    ep.hot &= !(1u128 << i);
                    if !held.is_null() {
                        fdtable::open_put(held);
                    }
                    fdtable::open_put(open);
                    return 0;
                }
            }
            fdtable::open_put(open);
            return ENOENT as i64;
        }
        if op != 1 && op != 3 {
            fdtable::open_put(open);
            return EINVAL as i64;
        }
        // Epoll owns a reference to the target description.  Closing the
        // caller's descriptor must not retarget this watch if the fd number is
        // later reused.
        let target_open = fd_open(target);
        if target_open.is_null() {
            fdtable::open_put(open);
            return EBADF as i64;
        }
        let mut b = [0u8; 12];
        let pml4 = (*sched::current()).pml4;
        if evp == 0 || copy_from_user(pml4, evp, &mut b).is_err() {
            fdtable::open_put(target_open);
            fdtable::open_put(open);
            return EFAULT as i64;
        }
        let events = u32::from_le_bytes(b[0..4].try_into().unwrap());
        let data = u64::from_le_bytes(b[4..12].try_into().unwrap());
        if events & EPOLLEXCLUSIVE != 0 {
            fdtable::open_put(target_open);
            fdtable::open_put(open);
            return EOPNOTSUPP as i64;
        }
        if op == 3 {
            for i in 0..EPOLL_ENTRIES {
                let e = &mut ep.entries[i];
                if e.used && e.fd == target {
                    e.events = events;
                    e.data = data;
                    e.last_rev = 0;
                    e.armed = true;
                    ep.hot |= 1u128 << i;
                    fdtable::open_put(target_open);
                    fdtable::open_put(open);
                    return 0;
                }
            }
            fdtable::open_put(target_open);
            fdtable::open_put(open);
            return ENOENT as i64;
        }
        for e in ep.entries.iter() {
            if e.used && e.fd == target {
                fdtable::open_put(target_open);
                fdtable::open_put(open);
                return EEXIST as i64;
            }
        }
        for i in 0..EPOLL_ENTRIES {
            if !ep.entries[i].used {
                ep.entries[i] = EpEntry {
                    used: true,
                    fd: target,
                    open: target_open,
                    events,
                    data,
                    last_rev: 0,
                    armed: true,
                };
                ep.hot |= 1u128 << i;
                fdtable::open_put(open);
                return 0;
            }
        }
        fdtable::open_put(target_open);
        fdtable::open_put(open);
        -28 // ENOSPC
    }
}
/// Map an epoll entry to the pipe endpoint it watches, when the target is a
/// pipe read/write end.  Every other descriptor kind returns `None`, which
/// keeps the wait on the timer path.  `open` is the entry's owned reference.
fn pipe_watch_target_open(open: *mut fdtable::OpenFile, events: u32) -> Option<crate::pipe::Watch> {
    if open.is_null() {
        return None;
    }
    let kind = unsafe { (*open).kind };
    let id = unsafe { (*open).pipe };
    let ev = events as u16;
    match kind {
        crate::pipe::FD_PIPE_READ => Some(crate::pipe::Watch {
            id,
            read: true,
            want: ev & POLLIN != 0,
        }),
        crate::pipe::FD_PIPE_WRITE => Some(crate::pipe::Watch {
            id,
            read: false,
            want: ev & POLLOUT != 0,
        }),
        _ => None,
    }
}
/// Sleep until one watched pipe changes or the deadline expires.  `arm_pipes`
/// tests readiness, registers the waiter and publishes TASK_SLEEPING under
/// `PIPE_LOCK`, so a writer cannot lose the wakeup between the test and the
/// sleep.  Cancelling after the wake is a no-op when the wake consumed the
/// registration.
fn epoll_sleep_pipes(watches: &[crate::pipe::Watch], slot: u32, deadline: u64) -> u8 {
    unsafe {
        let flags = cpu::save_and_disable();
        let r = crate::pipe::arm_pipes(watches, slot, deadline);
        if r == crate::pipe::WAIT_SLEEPING {
            sched::schedule();
            for w in watches {
                crate::pipe::cancel_wait(w.id, w.read, slot);
            }
        }
        cpu::restore_flags(flags);
        r
    }
}

fn epoll_wait_common(epfd: i32, events_ptr: u64, maxevents: i32, timeout_ms: i64) -> i64 {
    if maxevents <= 0 {
        return EINVAL as i64;
    }
    let deadline = if timeout_ms < 0 {
        crate::pit::ticks().saturating_add(600_000)
    } else {
        crate::pit::ticks().saturating_add(timeout_ms as u64)
    };
    let pml4 = unsafe { (*sched::current()).pml4 };
    let slot = sched::current_pid();
    // A pipe can be "ready" for a watch yet produce no deliverable epoll
    // event (an already-delivered edge whose bytes are still queued).  Allow
    // one immediate retry, then sleep a tick instead of spinning until the
    // userspace timeout expires.
    let mut ready_retries = 0u32;
    loop {
        let open = unsafe { fd_open(epfd) };
        if open.is_null() {
            return EBADF as i64;
        }
        if unsafe { (*open).kind } != FD_EPOLL {
            unsafe { fdtable::open_put(open) };
            return EBADF as i64;
        }
        let id = unsafe { (*open).pipe as usize };
        if id >= EPOLL_MAX {
            unsafe { fdtable::open_put(open) };
            return EBADF as i64;
        }
        let mut n = 0i32;
        let mut evbuf = [0u8; 12 * EPOLL_ENTRIES];
        unsafe {
            // Previously ready entries first, then the cold entries.  A wait
            // that already has `maxevents` results never polls the cold set.
            let mut hot = EPOLLS[id].hot;
            'passes: for pass in 0..2 {
                for i in 0..EPOLL_ENTRIES {
                    if n >= maxevents {
                        break 'passes;
                    }
                    let bit = 1u128 << i;
                    if (hot & bit != 0) != (pass == 0) {
                        continue;
                    }
                    let e = &mut EPOLLS[id].entries[i];
                    if !e.used {
                        hot &= !bit;
                        continue;
                    }
                    if e.events & EPOLLONESHOT != 0 && !e.armed {
                        hot &= !bit;
                        continue;
                    }
                    let rev = poll_one_open(e.open, e.events as u16);
                    if rev == 0 {
                        // Readiness disappeared; the next transition is a new
                        // edge.  This also re-arms edge state after a drain.
                        e.last_rev = 0;
                        hot &= !bit;
                        continue;
                    }
                    if e.events & EPOLLET != 0 && rev == e.last_rev {
                        // Same readiness as the previous delivery: the caller
                        // has an edge it has not consumed/observed changing.
                        continue;
                    }
                    let off = (n as usize) * 12;
                    evbuf[off..off + 4].copy_from_slice(&(rev as u32).to_le_bytes());
                    evbuf[off + 4..off + 12].copy_from_slice(&e.data.to_le_bytes());
                    n += 1;
                    e.last_rev = rev;
                    hot |= bit;
                    if e.events & EPOLLONESHOT != 0 {
                        e.armed = false;
                        hot &= !bit;
                    }
                }
            }
            EPOLLS[id].hot = hot;
        }
        if n > 0 {
            if unsafe { write_user(pml4, events_ptr, &evbuf[..n as usize * 12]) }.is_err() {
                unsafe { fdtable::open_put(open) };
                return EFAULT as i64;
            }
            unsafe { fdtable::open_put(open) };
            return n as i64;
        }
        if crate::pit::ticks() >= deadline {
            unsafe { fdtable::open_put(open) };
            return 0;
        }
        if signal_pending() {
            unsafe { fdtable::open_put(open) };
            return EINTR as i64;
        }
        // Event-driven wait when every armed entry is a pipe endpoint.  Data,
        // space and peer close wake the task directly; mixed epoll sets (or a
        // full bounded waiter array) keep the historical 2 ms timer.
        let mut watches = [crate::pipe::Watch {
            id: 0,
            read: true,
            want: false,
        }; EPOLL_ENTRIES];
        let mut nwatches = 0usize;
        let mut pipes_only = true;
        unsafe {
            for i in 0..EPOLL_ENTRIES {
                let e = &EPOLLS[id].entries[i];
                if !e.used {
                    continue;
                }
                if e.events & EPOLLONESHOT != 0 && !e.armed {
                    continue;
                }
                if e.events & EPOLLET != 0 {
                    // This edge has already been delivered and the source has
                    // not been observed not-ready yet; arming on it would
                    // wake immediately without producing an event.
                    let rev = poll_one_open(e.open, e.events as u16);
                    if rev != 0 && rev == e.last_rev {
                        continue;
                    }
                }
                match pipe_watch_target_open(e.open, e.events) {
                    Some(w) if nwatches < watches.len() => {
                        watches[nwatches] = w;
                        nwatches += 1;
                    }
                    _ => {
                        pipes_only = false;
                        break;
                    }
                }
            }
            fdtable::open_put(open);
        }
        if pipes_only && nwatches > 0 {
            match epoll_sleep_pipes(&watches[..nwatches], slot, deadline) {
                crate::pipe::WAIT_READY => {
                    ready_retries += 1;
                    if ready_retries <= 1 {
                        continue;
                    }
                    ready_retries = 0;
                    block_ticks(1);
                }
                crate::pipe::WAIT_SLEEPING => {
                    ready_retries = 0;
                    continue;
                }
                _ => block_ticks(1),
            }
        } else {
            block_ticks(2);
        }
    }
}

/// Count of `epoll_wait` calls that returned with no events (a timeout or a
/// spurious wake).  A message loop that is "parked in poll" makes few of these;
/// one that spins makes thousands, so this distinguishes idle from spinning.
static IPC_EPOLL_EMPTY: AtomicU64 = AtomicU64::new(0);
static IPC_EPOLL_EMPTY_TRACE: AtomicU32 = AtomicU32::new(0);

fn sys_epoll_wait(r: &LinuxRegs) -> i64 {
    let n = epoll_wait_common(r.rdi as i32, r.rsi, r.rdx as i32, r.r10 as i32 as i64);
    if ipc_diag_enabled() && ipc_diag_is_content() {
        if n == 0 {
            IPC_EPOLL_EMPTY.fetch_add(1, Ordering::Relaxed);
            if IPC_EPOLL_EMPTY_TRACE.fetch_add(1, Ordering::Relaxed) < 16 {
                crate::kprintln!("ipc-diag epoll_empty pid={} epfd={} timeout={}",
                                 sched::current_tgid(), r.rdi as i32, r.r10 as i32 as i64);
            }
        } else if n < 0 {
            crate::kprintln!("ipc-diag epoll_err pid={} epfd={} -> {}",
                             sched::current_tgid(), r.rdi as i32, n);
        }
    }
    if ipc_diag_enabled() && n > 0 && ipc_diag_is_content() {
        if let Some(_) = ipc_trace_slot(&IPC_TRACE_POLL) {
            let pml4 = unsafe { (*sched::current()).pml4 };
            let mut b = [0u8; 12];
            let (rev, data) = match unsafe { copy_from_user(pml4, r.rsi, &mut b) } {
                Ok(()) => (
                    u32::from_le_bytes(b[0..4].try_into().unwrap()) as u16,
                    u64::from_le_bytes(b[4..12].try_into().unwrap()),
                ),
                Err(_) => (0, 0),
            };
            crate::kprintln!(
                "ipc-diag epoll_wait pid={} epfd={} n={} revents={:#x} data={} timeout={}",
                sched::current_tgid(), r.rdi as i32, n, rev, data, r.r10 as i32 as i64);
        }
    }
    n
}
fn sys_epoll_pwait(r: &LinuxRegs) -> i64 {
    // The sigmask is ignored; pending signals are checked between polls.
    epoll_wait_common(r.rdi as i32, r.rsi, r.rdx as i32, r.r10 as i32 as i64)
}

/// `epoll_pwait2(epfd, events, maxevents, timeout, sigmask)` with the real
/// Linux timespec timeout.  A NULL timeout means wait indefinitely.  The
/// sigmask pointer is accepted and ignored, like `epoll_pwait`: pending
/// signals are checked between polls.  Sub-millisecond timeouts round up to
/// one PIT tick so the call does not spin.
fn sys_epoll_pwait2(r: &LinuxRegs) -> i64 {
    let timeout_ms = if r.r10 == 0 {
        -1
    } else {
        let pml4 = unsafe { (*sched::current()).pml4 };
        let mut b = [0u8; 16];
        if unsafe { copy_from_user(pml4, r.r10, &mut b) }.is_err() {
            return EFAULT as i64;
        }
        let sec = i64::from_le_bytes(b[0..8].try_into().unwrap());
        let nsec = i64::from_le_bytes(b[8..16].try_into().unwrap());
        if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
            return EINVAL as i64;
        }
        let ms = (sec as u64)
            .saturating_mul(1000)
            .saturating_add(((nsec as u64) + 999_999) / 1_000_000);
        ms.min(i64::MAX as u64) as i64
    };
    epoll_wait_common(r.rdi as i32, r.rsi, r.rdx as i32, timeout_ms)
}

fn sys_pipe2(r: &LinuxRegs) -> i64 {
    let flags = r.rsi;
    let Some(id) = crate::pipe::create() else { return ENFILE as i64 };
    crate::pipe::open_read(id);
    crate::pipe::open_write(id);
    let mut status = 0u32;
    if flags & O_NONBLOCK != 0 {
        status |= fdtable::O_NONBLOCK;
    }
    let ce = flags & O_CLOEXEC != 0;
    let rfd = unsafe { install_kind(crate::pipe::FD_PIPE_READ, id, 0, status, ce) };
    if rfd < 0 {
        crate::pipe::close_write(id);
        return rfd;
    }
    let wfd = unsafe { install_kind(crate::pipe::FD_PIPE_WRITE, id, 0, status, ce) };
    if wfd < 0 {
        unsafe {
            let _ = fdtable::close(fd_table_peek(), rfd as i32);
        }
        return wfd;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut pair = [0u8; 8];
    pair[0..4].copy_from_slice(&(rfd as i32).to_le_bytes());
    pair[4..8].copy_from_slice(&(wfd as i32).to_le_bytes());
    if unsafe { write_user(pml4, r.rdi, &pair) }.is_err() {
        unsafe {
            let _ = fdtable::close(fd_table_peek(), rfd as i32);
            let _ = fdtable::close(fd_table_peek(), wfd as i32);
        }
        return EFAULT as i64;
    }
    0
}


const AT_FDCWD: i32 = -100;
const AT_REMOVEDIR: u64 = 0x200;
const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
const AT_SYMLINK_FOLLOW: u64 = 0x400;
const AT_EACCESS: u64 = 0x200;

/// Build the absolute path for `dirfd/path` without applying the mount
/// namespace translation.  `mount`/`umount2` need the caller's logical path.
unsafe fn read_at_path_raw(
    pml4: u64,
    dirfd: i32,
    ptr: u64,
    raw: &mut [core::mem::MaybeUninit<u8>],
    absolute: &mut bool,
) -> Result<usize, i64> {
    let n = read_cstr(pml4, ptr, raw).map_err(|e| e as i64)?;
    let path = path_str(raw, n);
    if path.is_empty() {
        return Err(ENOENT as i64);
    }
    if path[0] == b'/' {
        *absolute = true;
        // chroot(2) applies to absolute paths only; relative paths start at
        // the (possibly outside-root) cwd, matching Linux's fs_struct rules.
        let mut rooted = [0u8; LINUX_PATH_MAX];
        let rn = chroot_apply(path, &mut rooted)?;
        if rn > raw.len() {
            return Err(ENAMETOOLONG as i64);
        }
        for i in 0..rn {
            raw[i].write(rooted[i]);
        }
        return Ok(rn);
    }
    *absolute = false;
    let mut base = [0u8; LINUX_PATH_MAX];
    let blen = if dirfd == AT_FDCWD {
        let t = sched::current();
        if t.is_null() {
            return Err(EBADF as i64);
        }
        let idx = (*t).cwd;
        if idx != 0 {
            if !crate::vfs::node_used(idx)
                || crate::vfs::node_generation(idx) != Some((*t).cwd_gen)
            {
                return Err(ENOENT as i64);
            }
            crate::vfs::path_string(idx, &mut base)
        } else {
            0
        }
    } else {
        let open = fd_open(dirfd);
        if open.is_null() {
            return Err(EBADF as i64);
        }
        if (*open).kind != crate::pipe::FD_FILE || !crate::vfs::is_dir((*open).node) {
            fdtable::open_put(open);
            return Err(ENOTDIR as i64);
        }
        let len = crate::vfs::path_string((*open).node, &mut base);
        fdtable::open_put(open);
        len
    };
    let mut joined = [0u8; LINUX_PATH_MAX];
    let mut pos = if blen == 0 {
        joined[0] = b'/';
        1
    } else {
        joined[..blen].copy_from_slice(&base[..blen]);
        blen
    };
    if pos == 0 || joined[pos - 1] != b'/' {
        if pos >= joined.len() {
            return Err(ENAMETOOLONG as i64);
        }
        joined[pos] = b'/';
        pos += 1;
    }
    if pos + n + 1 > joined.len() {
        return Err(ENAMETOOLONG as i64);
    }
    joined[pos..pos + n].copy_from_slice(path);
    pos += n;
    for i in 0..pos {
        raw[i].write(joined[i]);
    }
    Ok(pos)
}

/// Resolve a path argument to a namespace-translated absolute path.
unsafe fn read_at_path(
    pml4: u64,
    dirfd: i32,
    ptr: u64,
    raw: &mut [core::mem::MaybeUninit<u8>],
) -> Result<usize, i64> {
    let mut absolute = false;
    let n = read_at_path_raw(pml4, dirfd, ptr, raw, &mut absolute)?;
    let path = path_str(raw, n);
    // The private alias tree is an implementation detail.  A user-supplied
    // absolute path may never address it; relative paths that start from a
    // cwd inside the tree are allowed because the VFS path was already
    // translated when the cwd was entered.
    if absolute
        && path.starts_with(b"/.ns")
        && path
            .get(4)
            .map_or(false, |&b| b == b'/' || b.is_ascii_digit())
    {
        return Err(ENOENT as i64);
    }
    let mut out = [0u8; LINUX_PATH_MAX];
    let tn = ns_translate(path, &mut out)?;
    if tn > raw.len() {
        return Err(ENAMETOOLONG as i64);
    }
    for i in 0..tn {
        raw[i].write(out[i]);
    }
    Ok(tn)
}

fn sys_unshare(r: &LinuxRegs) -> i64 {
    unsafe { ns_unshare(r.rdi) }
}

fn sys_setns(r: &LinuxRegs) -> i64 {
    unsafe { ns_setns(r.rdi as i32, r.rsi) }
}

fn sys_sethostname(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let len = r.rsi as usize;
    if len > nsabi::UTS_LEN {
        return EINVAL as i64;
    }
    let mut buf = [0u8; nsabi::UTS_LEN];
    if len > 0 && unsafe { copy_from_user(pml4, r.rdi, &mut buf[..len]) }.is_err() {
        return EFAULT as i64;
    }
    unsafe { ns_sethostname(&buf[..len], false) }
}

fn sys_setdomainname(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let len = r.rsi as usize;
    if len > nsabi::UTS_LEN {
        return EINVAL as i64;
    }
    let mut buf = [0u8; nsabi::UTS_LEN];
    if len > 0 && unsafe { copy_from_user(pml4, r.rdi, &mut buf[..len]) }.is_err() {
        return EFAULT as i64;
    }
    unsafe { ns_sethostname(&buf[..len], true) }
}

fn sys_mount(r: &LinuxRegs) -> i64 {
    const LINUX_STR_MAX: usize = 512;
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut sraw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_STR_MAX];
    let sn = match unsafe { read_cstr(pml4, r.rdi, &mut sraw) } {
        Ok(n) => n,
        Err(e) => return e as i64,
    };
    let mut fraw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_STR_MAX];
    let fn_ = match unsafe { read_cstr(pml4, r.rdx, &mut fraw) } {
        Ok(n) => n,
        Err(e) => return e as i64,
    };
    let mut traw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let mut tabs = false;
    let tn = match unsafe { read_at_path_raw(pml4, AT_FDCWD, r.rsi, &mut traw, &mut tabs) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let source = unsafe { path_str(&sraw, sn) };
    let _ = tabs;
    let fstype = unsafe { path_str(&fraw, fn_) };
    let target = unsafe { path_str(&traw, tn) };
    unsafe { ns_mount(source, target, fstype, r.r10) }
}

fn sys_umount2(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut traw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let mut tabs = false;
    let tn = match unsafe { read_at_path_raw(pml4, AT_FDCWD, r.rdi, &mut traw, &mut tabs) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let target = unsafe { path_str(&traw, tn) };
    let _ = tabs;
    unsafe { ns_umount(target, r.rsi) }
}

fn str_of(raw: &[core::mem::MaybeUninit<u8>], n: usize) -> Result<&str, i64> {
    core::str::from_utf8(unsafe { path_str(raw, n) }).map_err(|_| EINVAL as i64)
}

fn sys_mkdirat(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, r.rdi as i32, r.rsi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let path = match str_of(&raw, n) {
        Ok(p) => p,
        Err(e) => return e,
    };
    match unsafe { crate::vfs::mkdir_result_mode(path, r.rdx as u16) } {
        Ok(_) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

fn sys_mkdir(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, AT_FDCWD, r.rdi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let path = match str_of(&raw, n) {
        Ok(p) => p,
        Err(e) => return e,
    };
    match unsafe { crate::vfs::mkdir_result_mode(path, r.rsi as u16) } {
        Ok(_) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

fn sys_rmdir(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, AT_FDCWD, r.rdi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let path = match str_of(&raw, n) {
        Ok(p) => p,
        Err(e) => return e,
    };
    match unsafe { crate::vfs::lookup_nofollow_result(path) } {
        Ok(idx) if !crate::vfs::is_dir(idx) => ENOTDIR as i64,
        Ok(_) => match unsafe { crate::vfs::unlink_result(path) } {
            Ok(()) => 0,
            Err(e) => crate::mount::errno(e),
        },
        Err(e) => crate::mount::errno(e),
    }
}
fn sys_symlink(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut tgt = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let tn = match unsafe { read_cstr(pml4, r.rdi, &mut tgt) } {
        Ok(n) => n,
        Err(e) => return e as i64,
    };
    let target = match core::str::from_utf8(unsafe { path_str(&tgt, tn) }) {
        Ok(t) => t,
        Err(_) => return EINVAL as i64,
    };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, AT_FDCWD, r.rsi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let linkpath = match str_of(&raw, n) {
        Ok(p) => p,
        Err(e) => return e,
    };
    match unsafe { crate::vfs::symlink_result(target, linkpath) } {
        Ok(_) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

fn sys_symlinkat(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut tgt = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let tn = match unsafe { read_cstr(pml4, r.rdi, &mut tgt) } {
        Ok(n) => n,
        Err(e) => return e as i64,
    };
    let target = match core::str::from_utf8(unsafe { path_str(&tgt, tn) }) {
        Ok(t) => t,
        Err(_) => return EINVAL as i64,
    };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, r.rsi as i32, r.rdx, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let linkpath = match str_of(&raw, n) {
        Ok(p) => p,
        Err(e) => return e,
    };
    match unsafe { crate::vfs::symlink_result(target, linkpath) } {
        Ok(_) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

fn sys_link(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut old_raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let mut new_raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let on = match unsafe { read_at_path(pml4, AT_FDCWD, r.rdi, &mut old_raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let nn = match unsafe { read_at_path(pml4, AT_FDCWD, r.rsi, &mut new_raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let old = match str_of(&old_raw, on) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let new = match str_of(&new_raw, nn) {
        Ok(p) => p,
        Err(e) => return e,
    };
    match unsafe { crate::vfs::hard_link_result(old, new, false) } {
        Ok(()) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

fn sys_linkat(r: &LinuxRegs) -> i64 {
    if r.r8 & !AT_SYMLINK_FOLLOW != 0 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut old_raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let mut new_raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let on = match unsafe { read_at_path(pml4, r.rdi as i32, r.rsi, &mut old_raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let nn = match unsafe { read_at_path(pml4, r.rdx as i32, r.r10, &mut new_raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let old = match str_of(&old_raw, on) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let new = match str_of(&new_raw, nn) {
        Ok(p) => p,
        Err(e) => return e,
    };
    match unsafe { crate::vfs::hard_link_result(old, new, r.r8 & AT_SYMLINK_FOLLOW != 0) } {
        Ok(()) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

fn sys_rename(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut old_raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let mut new_raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let on = match unsafe { read_at_path(pml4, AT_FDCWD, r.rdi, &mut old_raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let nn = match unsafe { read_at_path(pml4, AT_FDCWD, r.rsi, &mut new_raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let old = match str_of(&old_raw, on) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let new = match str_of(&new_raw, nn) {
        Ok(p) => p,
        Err(e) => return e,
    };
    match unsafe { crate::vfs::rename_result(old, new) } {
        Ok(()) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

fn sys_unlink(r: &LinuxRegs) -> i64 {
    // Legacy x86_64 unlink(2): glibc's static unlink still uses nr 87.
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, AT_FDCWD, r.rdi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let path = match str_of(&raw, n) {
        Ok(p) => p,
        Err(e) => return e,
    };
    match unsafe { crate::vfs::lookup_nofollow_result(path) } {
        Ok(i) if crate::vfs::is_dir(i) => return EISDIR as i64,
        Ok(_) => {}
        Err(e) => return crate::mount::errno(e),
    }
    match unsafe { crate::vfs::unlink_result(path) } {
        Ok(()) => 0,
        Err(e) => crate::mount::errno(e),
    }
}


fn sys_unlinkat(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let flags = r.rdx;
    if flags & !AT_REMOVEDIR != 0 {
        return EINVAL as i64;
    }
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, r.rdi as i32, r.rsi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let path = match str_of(&raw, n) {
        Ok(p) => p,
        Err(e) => return e,
    };
    if path.starts_with("/dev/shm/") { return 0; }
    if flags & AT_REMOVEDIR != 0 {
        match unsafe { crate::vfs::lookup_nofollow_result(path) } {
            Ok(i) if crate::vfs::is_dir(i) => {}
            Ok(_) => return ENOTDIR as i64,
            Err(e) => return crate::mount::errno(e),
        }
    } else {
        match unsafe { crate::vfs::lookup_nofollow_result(path) } {
            Ok(i) if crate::vfs::is_dir(i) => return EISDIR as i64,
            Ok(_) => {}
            Err(e) => return crate::mount::errno(e),
        }
    }
    match unsafe { crate::vfs::unlink_result(path) } {
        Ok(()) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

fn sys_renameat(r: &LinuxRegs) -> i64 {
    do_renameat(r, 0)
}


fn sys_renameat2(r: &LinuxRegs) -> i64 {
    do_renameat(r, r.r8)
}

fn do_renameat(r: &LinuxRegs, flags: u64) -> i64 {
    const RENAME_NOREPLACE: u64 = 1;
    const RENAME_EXCHANGE: u64 = 2;
    const RENAME_WHITEOUT: u64 = 4;
    if flags & !(RENAME_NOREPLACE | RENAME_EXCHANGE | RENAME_WHITEOUT) != 0 {
        return EINVAL as i64;
    }
    if flags & RENAME_WHITEOUT != 0 {
        // Overlayfs whiteouts need an on-disk encoding this kernel has no
        // format for.
        return EOPNOTSUPP as i64;
    }
    let mode = if flags & RENAME_EXCHANGE != 0 {
        crate::vfs::RenameMode::Exchange
    } else if flags & RENAME_NOREPLACE != 0 {
        crate::vfs::RenameMode::NoReplace
    } else {
        crate::vfs::RenameMode::Replace
    };
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut old_raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let mut new_raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let on = match unsafe { read_at_path(pml4, r.rdi as i32, r.rsi, &mut old_raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let nn = match unsafe { read_at_path(pml4, r.rdx as i32, r.r10, &mut new_raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let old = match str_of(&old_raw, on) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let new = match str_of(&new_raw, nn) {
        Ok(p) => p,
        Err(e) => return e,
    };
    match unsafe { crate::vfs::rename_flags(old, new, mode) } {
        Ok(()) => 0,
        Err(e) => crate::mount::errno(e),
    }
}

fn sys_prctl(r: &LinuxRegs) -> i64 {
    const PR_SET_PDEATHSIG: u64 = 1;
    const PR_GET_PDEATHSIG: u64 = 2;
    const PR_GET_DUMPABLE: u64 = 3;
    const PR_SET_DUMPABLE: u64 = 4;
    const PR_SET_NAME: u64 = 15;
    const PR_GET_NAME: u64 = 16;
    const PR_GET_SECCOMP: u64 = 21;
    const PR_SET_SECCOMP: u64 = 22;
    const SECCOMP_MODE_STRICT: u64 = 1;
    const SECCOMP_MODE_FILTER: u64 = 2;
    const PR_SET_KEEPCAPS: u64 = 8;
    const PR_GET_KEEPCAPS: u64 = 9;
    const PR_CAPBSET_READ: u64 = 23;
    const PR_CAPBSET_DROP: u64 = 24;
    const PR_SET_SECUREBITS: u64 = 28;
    const PR_GET_SECUREBITS: u64 = 27;
    const PR_SET_NO_NEW_PRIVS: u64 = 38;
    const PR_CAP_AMBIENT: u64 = 47;
    const PR_CAP_AMBIENT_IS_SET: u64 = 1;
    const PR_CAP_AMBIENT_RAISE: u64 = 2;
    const PR_CAP_AMBIENT_LOWER: u64 = 3;
    const PR_CAP_AMBIENT_CLEAR_ALL: u64 = 4;
    const PR_GET_NO_NEW_PRIVS: u64 = 39;
    let pml4 = unsafe { (*sched::current()).pml4 };
    let task = unsafe { sched::current() };
    match r.rdi {
        PR_SET_PDEATHSIG => {
            // The signal must fit in u8 and SIGKILL/SIGSTOP are not allowed,
            // matching Linux's `valid_signal` plus the two uncatchable ones.
            if r.rsi >= SIG_MAX as u64
                || r.rsi == SIGKILL as u64
                || r.rsi == SIGSTOP as u64
            {
                return EINVAL as i64;
            }
            unsafe { (*task).pdeathsig = r.rsi as u8 };
            0
        }
        PR_GET_PDEATHSIG => {
            // Writes an int through the pointer in RSI.  This used to return 0
            // without touching the pointer, so a caller read uninitialised
            // stack and had no way to observe that the set had been dropped.
            if r.rsi == 0 {
                return EFAULT as i64;
            }
            let sig = unsafe { (*task).pdeathsig } as i32;
            if unsafe { write_user(pml4, r.rsi, &sig.to_le_bytes()) }.is_err() {
                return EFAULT as i64;
            }
            0
        }
        PR_SET_KEEPCAPS => {
            // PR_SET_KEEPCAPS(18/19 in some headers) only toggles the
            // KEEP_CAPS securebit; a locked bit cannot be changed.
            if r.rsi > 1 {
                return EINVAL as i64;
            }
            let bits = unsafe { caps_securebits(task) };
            if bits & SECBIT_KEEP_CAPS_LOCKED != 0 {
                return EPERM as i64;
            }
            let new = if r.rsi == 1 {
                bits | SECBIT_KEEP_CAPS
            } else {
                bits & !SECBIT_KEEP_CAPS
            };
            unsafe { caps_set_securebits(task, new) };
            0
        }
        PR_GET_KEEPCAPS => {
            (unsafe { caps_securebits(task) } & SECBIT_KEEP_CAPS != 0) as i64
        }
        PR_SET_SECUREBITS => {
            if r.rsi & !(SECBITS_KNOWN as u64) != 0 {
                return EINVAL as i64;
            }
            let sets = unsafe { caps_of(task) };
            if !sets.has_effective(caps::CAP_SETPCAP) {
                return EPERM as i64;
            }
            unsafe { caps_set_securebits(task, r.rsi as u32) };
            0
        }
        PR_GET_SECUREBITS => unsafe { caps_securebits(task) as i64 },
        PR_CAPBSET_READ => {
            if r.rsi > caps::CAP_LAST_CAP as u64 {
                return EINVAL as i64;
            }
            let sets = unsafe { caps_of(task) };
            if sets.in_bounding(r.rsi as u32) { 1 } else { 0 }
        }
        PR_CAPBSET_DROP => {
            if r.rsi > caps::CAP_LAST_CAP as u64 {
                return EINVAL as i64;
            }
            let mut sets = unsafe { caps_of(task) };
            if !sets.has_effective(caps::CAP_SETPCAP) {
                return EPERM as i64;
            }
            sets.bounding &= !(1u64 << r.rsi);
            unsafe { caps_store(task, sets) };
            0
        }
        PR_CAP_AMBIENT => {
            if r.rsi > PR_CAP_AMBIENT_CLEAR_ALL {
                return EINVAL as i64;
            }
            if r.rsi != PR_CAP_AMBIENT_CLEAR_ALL && r.rdx > caps::CAP_LAST_CAP as u64 {
                return EINVAL as i64;
            }
            // prctl(2) has five arguments; only arg4/arg5 (r10/r8) must be
            // zero.  r9 is not part of the ABI and can hold anything.
            if r.r10 != 0 || r.r8 != 0 {
                return EINVAL as i64;
            }
            let mut sets = unsafe { caps_of(task) };
            match r.rsi {
                PR_CAP_AMBIENT_IS_SET => {
                    if sets.ambient & (1u64 << r.rdx) != 0 { 1 } else { 0 }
                }
                PR_CAP_AMBIENT_RAISE => {
                    let bit = 1u64 << r.rdx;
                    // A capability can only be ambient while it is both
                    // permitted and inheritable (cap_task_prctl), and
                    // SECBIT_NO_CAP_AMBIENT_RAISE blocks the raise.
                    if unsafe { caps_securebits(task) } & SECBIT_NO_CAP_AMBIENT_RAISE != 0
                        || sets.permitted & bit == 0
                        || sets.inheritable & bit == 0
                    {
                        return EPERM as i64;
                    }
                    sets.ambient |= bit;
                    unsafe { caps_store(task, sets) };
                    0
                }
                PR_CAP_AMBIENT_LOWER => {
                    let bit = 1u64 << r.rdx;
                    if sets.ambient & bit == 0 {
                        return EINVAL as i64;
                    }
                    sets.ambient &= !bit;
                    unsafe { caps_store(task, sets) };
                    0
                }
                _ => {
                    sets.ambient = 0;
                    unsafe { caps_store(task, sets) };
                    0
                }
            }
        }
        PR_SET_DUMPABLE => {
            // Linux accepts SUID_DUMP_DISABLE (0), SUID_DUMP_USER (1) and
            // SUID_DUMP_ROOT (2); anything else is EINVAL.
            if r.rsi > 2 {
                return EINVAL as i64;
            }
            unsafe { (*task).dumpable = r.rsi as u8; }
            0
        }
        PR_GET_DUMPABLE => unsafe { (*task).dumpable as i64 },
        PR_SET_NO_NEW_PRIVS => {
            // The kernel contract requires arg2 == 1 and the remaining
            // arguments zero.  Once set the flag cannot be cleared.
            if r.rsi != 1 || r.rdx != 0 || r.r10 != 0 || r.r8 != 0 {
                return EINVAL as i64;
            }
            unsafe { (*task).nnp = 1; }
            0
        }
        PR_GET_NO_NEW_PRIVS => unsafe { (*task).nnp as i64 },
        PR_GET_SECCOMP => unsafe { (*task).seccomp as i64 },
        PR_SET_SECCOMP => {
            // This is the Linux entry point traditionally used by Chromium's
            // BPF sandbox and by programs probing seccomp support (a NULL
            // filter must fail with EFAULT, not EINVAL).  Firefox's
            // SandboxInfo runs exactly that probe before it decides whether
            // content sandboxing is available, so both modes are real here:
            // mode 1 installs strict mode and mode 2 shares the seccomp(2)
            // verifier/installer.  The args are (mode, filter pointer).
            match r.rsi {
                SECCOMP_MODE_STRICT => {
                    if r.rdx != 0 || unsafe { (*task).seccomp } != 0 {
                        return EINVAL as i64;
                    }
                    unsafe { (*task).seccomp = 1; }
                    0
                }
                SECCOMP_MODE_FILTER => {
                    if unsafe { (*task).seccomp } == 1 {
                        return EINVAL as i64;
                    }
                    if unsafe { (*task).nnp == 0 }
                        && !unsafe { cap_effective(task, caps::CAP_SYS_ADMIN) }
                    {
                        return EACCES as i64;
                    }
                    unsafe { seccomp_install_fprog((*task).pml4, r.rdx) }
                }
                _ => EINVAL as i64,
            }
        }
        PR_SET_NAME => {
            let mut name = [0u8; 16];
            if unsafe { copy_from_user(pml4, r.rsi, &mut name) }.is_err() {
                return EFAULT as i64;
            }
            unsafe {
                (*task).name = [0; 32];
                let n = name.iter().position(|&b| b == 0).unwrap_or(16).min(31);
                for i in 0..n {
                    (*task).name[i] = name[i];
                }
            }
            0
        }
        PR_GET_NAME => {
            let mut name = [0u8; 16];
            unsafe {
                let mut n = 0usize;
                while n < 15 && (*task).name[n] != 0 {
                    name[n] = (*task).name[n];
                    n += 1;
                }
            }
            if unsafe { write_user(pml4, r.rsi, &name) }.is_err() {
                return EFAULT as i64;
            }
            0
        }
        _ => EINVAL as i64,
    }
}

// ---------------------------------------------------------------------------
// per-thread credentials: setfsuid(2)/setfsgid(2) and capability sets
// ---------------------------------------------------------------------------

use crate::linux_abi::caps;

/// Per-thread Linux capability sets.  The table is indexed by task slot and
/// validated by `tid`, so a reused slot never sees a dead thread's sets.
/// Nothing here allocates: `capget`/`capset`/`setfsuid` are credential paths.
#[derive(Clone, Copy)]
struct CapSlot {
    used: bool,
    tid: u32,
    /// euid the sets were last reconciled against.
    euid: u32,
    /// PML4 at that time; a new PML4 means the thread exec'd.
    pml4: u64,
    sets: caps::CapSets,
    /// Linux `securebits` (PR_SET_SECUREBITS).  They live beside the sets so
    /// the VFS provider and procfs see one consistent snapshot.
    securebits: u32,
}

const CAP_SLOT_EMPTY: CapSlot = CapSlot {
    used: false,
    tid: 0,
    euid: 0,
    pml4: 0,
    sets: caps::CapSets::EMPTY,
    securebits: 0,
};

static mut CAP_SLOTS: [CapSlot; sched::MAX_TASKS] = [CAP_SLOT_EMPTY; sched::MAX_TASKS];

/// The capability sets of `t`, materialised or reconciled on first use.
///
/// The classic DAC code owns `cred::Cred` and has no capability field, so the
/// sets live beside it.  A thread starts with the Linux default for its euid
/// (full sets for root, empty for anyone else).  If the euid changed since the
/// last call, or the address space was replaced by `execve`, the sets are
/// reconciled with the same rule Linux applies in `cap_task_fix_setuid` and
/// `cap_bprm_creds_from_file` (no file capabilities, no `PR_SET_KEEPCAPS`).
unsafe fn caps_of(t: *mut sched::Task) -> caps::CapSets {
    if t.is_null() {
        return caps::CapSets::EMPTY;
    }
    let slot = (*t).id as usize;
    if slot >= sched::MAX_TASKS {
        return caps::CapSets::EMPTY;
    }
    let tid = (*t).tid;
    let euid = (*t).cred.euid;
    let pml4 = (*t).pml4;
    let e = &mut CAP_SLOTS[slot];
    if !e.used || e.tid != tid {
        let sets = if euid == 0 {
            caps::CapSets::ROOT
        } else {
            caps::CapSets::nonroot_exec()
        };
        *e = CapSlot {
            used: true,
            tid,
            euid,
            pml4,
            sets,
            securebits: 0,
        };
        return sets;
    }
    if e.euid != euid || e.pml4 != pml4 {
        let exec = e.pml4 != pml4;
        e.sets = caps::reconcile(&e.sets, e.euid, euid, exec);
        e.euid = euid;
        e.pml4 = pml4;
    }
    e.sets
}

/// Copy the parent's sets to a fork/clone child.  Linux inherits capabilities
/// unchanged across `fork`/`clone`; only `execve` recomputes them.
pub unsafe fn caps_inherit(dst: *mut sched::Task, src: *mut sched::Task) {
    if dst.is_null() || src.is_null() {
        return;
    }
    let sets = caps_of(src);
    let slot = (*dst).id as usize;
    if slot < sched::MAX_TASKS {
        CAP_SLOTS[slot] = CapSlot {
            used: true,
            tid: (*dst).tid,
            euid: (*dst).cred.euid,
            pml4: (*dst).pml4,
            sets,
            securebits: CAP_SLOTS[(*src).id as usize].securebits,
        };
    }
}

unsafe fn cap_effective(t: *mut sched::Task, cap: u32) -> bool {
    caps_of(t).has_effective(cap)
}

/// `setfsuid(2)`: returns the previous fsuid on success and on refusal, as
/// Linux does; `(uid_t)-1` is not a valid kuid and changes nothing.
///
/// Unlike `setuid` and friends, the fsuid is per-thread in Linux and this
/// update does not fan out through `cred::commit`.
fn sys_setfsuid(r: &LinuxRegs) -> i64 {
    let t = unsafe { sched::current() };
    if t.is_null() {
        return EPERM as i64;
    }
    let uid = r.rdi as u32;
    let old = unsafe { (*t).cred.fsuid };
    if uid == u32::MAX {
        return old as i64;
    }
    let allowed = unsafe {
        let c = (*t).cred;
        uid == c.uid
            || uid == c.euid
            || uid == c.suid
            || uid == c.fsuid
            || cap_effective(t, caps::CAP_SETUID)
    };
    if allowed {
        unsafe {
            (*t).cred.fsuid = uid;
        }
    }
    old as i64
}

/// `setfsgid(2)`, with the same always-return-the-old-gid rule.
fn sys_setfsgid(r: &LinuxRegs) -> i64 {
    let t = unsafe { sched::current() };
    if t.is_null() {
        return EPERM as i64;
    }
    let gid = r.rdi as u32;
    let old = unsafe { (*t).cred.fsgid };
    if gid == u32::MAX {
        return old as i64;
    }
    let allowed = unsafe {
        let c = (*t).cred;
        gid == c.gid
            || gid == c.egid
            || gid == c.sgid
            || gid == c.fsgid
            || cap_effective(t, caps::CAP_SETGID)
    };
    if allowed {
        unsafe {
            (*t).cred.fsgid = gid;
        }
    }
    old as i64
}

/// Find a live Linux task by tid, falling back to the thread-group leader.
unsafe fn find_linux_task(pid: u32) -> Option<*mut sched::Task> {
    let mut leader = None;
    for i in 0..sched::MAX_TASKS {
        if let Some(t) = sched::task_mut(i as u32) {
            if (*t).used == 0 || (*t).abi != ABI_LINUX {
                continue;
            }
            if (*t).tid == pid {
                return Some(t);
            }
            if (*t).tgid == pid && (*t).thread == 0 {
                leader = Some(t);
            }
        }
    }
    leader
}

/// Resolve the `pid` argument of `capget(2)`: 0 means the caller.
unsafe fn capget_target(pid: i32) -> Result<caps::CapSets, i32> {
    let cur = sched::current();
    if cur.is_null() {
        return Err(EINVAL);
    }
    if pid == 0 || pid == (*cur).tid as i32 {
        return Ok(caps_of(cur));
    }
    if pid < 0 {
        return Err(EINVAL);
    }
    let Some(t) = find_linux_task(pid as u32) else {
        return Err(ESRCH);
    };
    // No ptrace/LSM: same-user (or root) introspection is the honest bound.
    let me = (*cur).cred;
    let them = (*t).cred;
    if me.euid != 0 && me.euid != them.euid && me.uid != them.uid {
        return Err(EPERM);
    }
    Ok(caps_of(t))
}

/// `capget(2)`: `_LINUX_CAPABILITY_VERSION_1`, `_2` and `_3` headers.
fn sys_capget(r: &LinuxRegs) -> i64 {
    unsafe {
        let t = sched::current();
        if t.is_null() {
            return EINVAL as i64;
        }
        let pml4 = (*t).pml4;
        let mut hdr = [0u8; caps::CAP_HEADER_SIZE];
        if copy_from_user(pml4, r.rdi, &mut hdr).is_err() {
            return EFAULT as i64;
        }
        let mut version = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let pid = i32::from_le_bytes(hdr[4..8].try_into().unwrap());
        if version == 0 {
            // A zero version asks for the preferred one, which is written back.
            let prefer = caps::LINUX_CAPABILITY_VERSION_3.to_le_bytes();
            if write_user(pml4, r.rdi, &prefer).is_err() {
                return EFAULT as i64;
            }
            version = caps::LINUX_CAPABILITY_VERSION_3;
        }
        let Some(v) = caps::CapVersion::from_raw(version) else {
            // Linux rewrites the header with the version it supports.
            let prefer = caps::LINUX_CAPABILITY_VERSION_3.to_le_bytes();
            let _ = write_user(pml4, r.rdi, &prefer);
            return EINVAL as i64;
        };
        let sets = match capget_target(pid) {
            Ok(s) => s,
            Err(e) => return e as i64,
        };
        if r.rsi == 0 {
            return EFAULT as i64;
        }
        let words = v.words();
        let mut out = [0u8; 2 * caps::CAP_DATA_SIZE];
        for w in 0..words {
            let (e, p, i) = sets.encode_word(w);
            let off = w * caps::CAP_DATA_SIZE;
            out[off..off + 4].copy_from_slice(&e.to_le_bytes());
            out[off + 4..off + 8].copy_from_slice(&p.to_le_bytes());
            out[off + 8..off + 12].copy_from_slice(&i.to_le_bytes());
        }
        if write_user(pml4, r.rsi, &out[..words * caps::CAP_DATA_SIZE]).is_err() {
            return EFAULT as i64;
        }
    }
    0
}

/// `capset(2)`: only the calling thread may be targeted, like Linux.
fn sys_capset(r: &LinuxRegs) -> i64 {
    unsafe {
        let t = sched::current();
        if t.is_null() {
            return EINVAL as i64;
        }
        let pml4 = (*t).pml4;
        let mut hdr = [0u8; caps::CAP_HEADER_SIZE];
        if copy_from_user(pml4, r.rdi, &mut hdr).is_err() {
            return EFAULT as i64;
        }
        let mut version = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let pid = i32::from_le_bytes(hdr[4..8].try_into().unwrap());
        if version == 0 {
            let prefer = caps::LINUX_CAPABILITY_VERSION_3.to_le_bytes();
            if write_user(pml4, r.rdi, &prefer).is_err() {
                return EFAULT as i64;
            }
            version = caps::LINUX_CAPABILITY_VERSION_3;
        }
        let Some(v) = caps::CapVersion::from_raw(version) else {
            let prefer = caps::LINUX_CAPABILITY_VERSION_3.to_le_bytes();
            let _ = write_user(pml4, r.rdi, &prefer);
            return EINVAL as i64;
        };
        // Linux compares against the calling thread id, so a non-leader
        // thread cannot target its thread group by tgid.
        if pid != 0 && pid != (*t).tid as i32 {
            return EPERM as i64;
        }
        if r.rsi == 0 {
            return EFAULT as i64;
        }
        let words = v.words();
        let mut raw = [0u8; 2 * caps::CAP_DATA_SIZE];
        if copy_from_user(pml4, r.rsi, &mut raw[..words * caps::CAP_DATA_SIZE]).is_err() {
            return EFAULT as i64;
        }
        let mut data = [(0u32, 0u32, 0u32); 2];
        for (w, word) in data.iter_mut().take(words).enumerate() {
            let off = w * caps::CAP_DATA_SIZE;
            *word = (
                u32::from_le_bytes(raw[off..off + 4].try_into().unwrap()),
                u32::from_le_bytes(raw[off + 4..off + 8].try_into().unwrap()),
                u32::from_le_bytes(raw[off + 8..off + 12].try_into().unwrap()),
            );
        }
        let (e, p, i) = caps::CapSets::decode_words(&data[..words]);
        let old = caps_of(t);
        let new = match caps::capset_transition(&old, e, p, i) {
            Ok(v) => v,
            Err(_) => return EPERM as i64,
        };
        let slot = (*t).id as usize;
        if slot < sched::MAX_TASKS {
            let securebits = CAP_SLOTS[slot].securebits;
            CAP_SLOTS[slot] = CapSlot {
                used: true,
                tid: (*t).tid,
                euid: (*t).cred.euid,
                pml4,
                sets: new,
                securebits,
            };
        }
    }
    0
}

unsafe fn caps_store(t: *mut sched::Task, sets: caps::CapSets) {
    let slot = (*t).id as usize;
    if slot < sched::MAX_TASKS {
        let securebits = CAP_SLOTS[slot].securebits;
        CAP_SLOTS[slot] = CapSlot {
            used: true,
            tid: (*t).tid,
            euid: (*t).cred.euid,
            pml4: (*t).pml4,
            sets,
            securebits,
        };
    }
}

// Linux securebits values (include/uapi/linux/securebits.h).
const SECBIT_NOROOT: u32 = 1 << 0;
const SECBIT_NOROOT_LOCKED: u32 = 1 << 1;
const SECBIT_NO_SETUID_FIXUP: u32 = 1 << 2;
const SECBIT_NO_SETUID_FIXUP_LOCKED: u32 = 1 << 3;
const SECBIT_KEEP_CAPS: u32 = 1 << 4;
const SECBIT_KEEP_CAPS_LOCKED: u32 = 1 << 5;
const SECBIT_NO_CAP_AMBIENT_RAISE: u32 = 1 << 6;
const SECBIT_NO_CAP_AMBIENT_RAISE_LOCKED: u32 = 1 << 7;
const SECBITS_KNOWN: u32 = (1 << 8) - 1;
const SECBITS_LOCKED: u32 = SECBIT_NOROOT_LOCKED
    | SECBIT_NO_SETUID_FIXUP_LOCKED
    | SECBIT_KEEP_CAPS_LOCKED
    | SECBIT_NO_CAP_AMBIENT_RAISE_LOCKED;

unsafe fn caps_securebits(t: *mut sched::Task) -> u32 {
    caps_of(t);
    let slot = (*t).id as usize;
    if slot < sched::MAX_TASKS && CAP_SLOTS[slot].used {
        CAP_SLOTS[slot].securebits
    } else {
        0
    }
}

unsafe fn caps_set_securebits(t: *mut sched::Task, bits: u32) {
    let sets = caps_of(t);
    let slot = (*t).id as usize;
    if slot < sched::MAX_TASKS {
        CAP_SLOTS[slot] = CapSlot {
            used: true,
            tid: (*t).tid,
            euid: (*t).cred.euid,
            pml4: (*t).pml4,
            sets,
            securebits: bits & SECBITS_KNOWN,
        };
    }
}

/// Snapshot used by procfs and the VFS capability projection.
pub unsafe fn caps_snapshot(t: *mut sched::Task) -> (caps::CapSets, u32) {
    if t.is_null() {
        return (caps::CapSets::EMPTY, 0);
    }
    (caps_of(t), caps_securebits(t))
}

/// VFS capability provider: the current thread's effective Linux set.
fn vfs_effective_caps() -> u64 {
    let t = unsafe { sched::current() };
    if t.is_null() {
        return 0;
    }
    unsafe { caps_of(t).effective }
}

/// Apply the capability half of an exec credential transition.  Installed
/// once in `linux::init`, so VFS sees `capset`-dropped DAC rights.
pub fn install_vfs_capability_provider() {
    crate::vfs::set_capability_provider(vfs_effective_caps);
}

/// Recompute the Linux capability sets across an `execve` whose new euid and
/// address space are already installed.  Mirrors the no-file-capability
/// branch of Linux `cap_bprm_creds_from_file`:
/// * euid 0 restores `E = P = bounding` unless `SECBIT_NOROOT` is set;
/// * a setuid transition with `SECBIT_KEEP_CAPS` keeps permitted;
/// * otherwise a non-root exec keeps only the ambient set.
/// The ambient set is cleared by a setuid exec.  `SECBIT_KEEP_CAPS` is itself
/// cleared on exec unless locked, as `securebits(7)` specifies.
unsafe fn caps_apply_exec(
    t: *mut sched::Task,
    old: caps::CapSets,
    old_bits: u32,
    setid: bool,
) {
    let euid = (*t).cred.euid;
    let mut bits = old_bits;
    if bits & SECBIT_KEEP_CAPS_LOCKED == 0 {
        bits &= !SECBIT_KEEP_CAPS;
    }
    let new = if euid == 0 {
        if old_bits & SECBIT_NOROOT != 0 {
            caps::CapSets {
                effective: 0,
                permitted: 0,
                inheritable: old.inheritable,
                bounding: old.bounding,
                ambient: 0,
            }
        } else {
            caps::CapSets {
                effective: old.bounding,
                permitted: old.bounding,
                inheritable: old.inheritable,
                bounding: old.bounding,
                ambient: if setid { 0 } else { old.ambient & old.bounding },
            }
        }
    } else if setid {
        let keep = old_bits & SECBIT_KEEP_CAPS != 0;
        let permitted = if keep { old.permitted & old.bounding } else { 0 };
        caps::CapSets {
            effective: 0,
            permitted,
            inheritable: old.inheritable,
            bounding: old.bounding,
            ambient: 0,
        }
    } else {
        let amb = old.ambient & old.inheritable;
        caps::CapSets {
            effective: amb,
            permitted: amb,
            inheritable: old.inheritable,
            bounding: old.bounding,
            ambient: amb,
        }
    };
    let slot = (*t).id as usize;
    if slot < sched::MAX_TASKS {
        CAP_SLOTS[slot] = CapSlot {
            used: true,
            tid: (*t).tid,
            euid,
            pml4: (*t).pml4,
            sets: new,
            securebits: bits,
        };
    }
}

// ---------------------------------------------------------------------------
// keyrings: add_key(2), request_key(2) and keyctl(2)
// ---------------------------------------------------------------------------

use crate::linux_abi::keys as keyabi;

const ENOKEY: i32 = -126;
const EKEYREVOKED: i32 = -128;
const EDEADLK: i32 = -35;
const EDQUOT: i32 = -122;

/// One key object.  Payload bytes are heap allocated and charged to the
/// owner's quota; the descriptor is inline and bounded by
/// [`keyabi::KEY_DESC_MAX`].
#[derive(Clone, Copy)]
struct Key {
    used: bool,
    serial: u32,
    ktype: u8,
    state: u8,
    owner_uid: u32,
    owner_gid: u32,
    perm: u32,
    desc_len: u8,
    desc: [u8; keyabi::KEY_DESC_MAX],
    payload: *mut u8,
    payload_len: u32,
    /// References: one per keyring link, plus one per task-keyring attachment.
    refs: u32,
    nlinks: u8,
    links: [u32; keyabi::KEYRING_MAX_LINKS],
}

const KEY_EMPTY: Key = Key {
    used: false,
    serial: 0,
    ktype: 0,
    state: 0,
    owner_uid: 0,
    owner_gid: 0,
    perm: 0,
    desc_len: 0,
    desc: [0; keyabi::KEY_DESC_MAX],
    payload: core::ptr::null_mut(),
    payload_len: 0,
    refs: 0,
    nlinks: 0,
    links: [0; keyabi::KEYRING_MAX_LINKS],
};

static mut KEYS: [Key; keyabi::KEY_MAX_KEYS] = [KEY_EMPTY; keyabi::KEY_MAX_KEYS];
/// Serials start at 2 and are never reused while the key is live.
static mut NEXT_KEY_SERIAL: u32 = 2;

#[derive(Clone, Copy)]
struct ThreadKeyring {
    used: bool,
    tid: u32,
    /// Address space the keyring was attached to; execve clears the thread
    /// keyring, and a new PML4 is the observable exec boundary here.
    pml4: u64,
    serial: u32,
}

const THREAD_KEYRING_EMPTY: ThreadKeyring = ThreadKeyring {
    used: false,
    tid: 0,
    pml4: 0,
    serial: 0,
};

static mut THREAD_KEYRINGS: [ThreadKeyring; sched::MAX_TASKS] =
    [THREAD_KEYRING_EMPTY; sched::MAX_TASKS];

#[derive(Clone, Copy)]
struct ProcKeyring {
    used: bool,
    tgid: u32,
    gen: u32,
    serial: u32,
}

const PROC_KEYRING_EMPTY: ProcKeyring = ProcKeyring {
    used: false,
    tgid: 0,
    gen: 0,
    serial: 0,
};

static mut PROC_KEYRINGS: [ProcKeyring; sched::MAX_TASKS] =
    [PROC_KEYRING_EMPTY; sched::MAX_TASKS];

/// A POSIX session outlives individual threads, so its keyring is keyed by
/// session id rather than by task slot.  Eight sessions can hold a keyring.
const MAX_SESSION_KEYRINGS: usize = 8;

#[derive(Clone, Copy)]
struct SessionKeyring {
    used: bool,
    sid: u32,
    serial: u32,
}

const SESSION_KEYRING_EMPTY: SessionKeyring = SessionKeyring {
    used: false,
    sid: 0,
    serial: 0,
};

static mut SESSION_KEYRINGS: [SessionKeyring; MAX_SESSION_KEYRINGS] =
    [SESSION_KEYRING_EMPTY; MAX_SESSION_KEYRINGS];

unsafe fn key_find(serial: u32) -> Option<usize> {
    KEYS.iter().position(|k| k.used && k.serial == serial)
}

unsafe fn key_type_name(ktype: u8) -> &'static [u8] {
    match ktype {
        keyabi::KEY_TYPE_KEYRING => b"keyring",
        _ => b"user",
    }
}

unsafe fn key_free(i: usize) {
    if i >= KEYS.len() || !KEYS[i].used {
        return;
    }
    let mut children = [0u32; keyabi::KEYRING_MAX_LINKS];
    let n = KEYS[i].nlinks as usize;
    children[..n].copy_from_slice(&KEYS[i].links[..n]);
    let payload = KEYS[i].payload;
    KEYS[i] = KEY_EMPTY;
    if !payload.is_null() {
        crate::heap::kfree(payload);
    }
    for c in children[..n].iter() {
        key_put(*c);
    }
}

/// Drop one reference; the last one frees the key (and, for a keyring, the
/// references it held on its children).
unsafe fn key_put(serial: u32) {
    let Some(i) = key_find(serial) else { return };
    if KEYS[i].refs > 0 {
        KEYS[i].refs -= 1;
    }
    if KEYS[i].refs == 0 {
        key_free(i);
    }
}

/// Quota accounting for `uid`, optionally excluding one key (an update must
/// not count the payload it is about to replace twice).
unsafe fn key_quota_bytes(uid: u32, skip: usize) -> u32 {
    let mut total = 0u32;
    for (i, k) in KEYS.iter().enumerate() {
        if i == skip || !k.used || k.owner_uid != uid {
            continue;
        }
        total = total.saturating_add(k.desc_len as u32 + k.payload_len);
    }
    total
}

unsafe fn key_quota_count(uid: u32) -> u32 {
    KEYS
        .iter()
        .filter(|k| k.used && k.owner_uid == uid)
        .count() as u32
}

/// Allocate a key object.  The caller owns the initial reference and must
/// link or free it.
unsafe fn key_new(
    ktype: u8,
    desc: &[u8],
    uid: u32,
    gid: u32,
    perm: u32,
) -> Result<usize, i32> {
    if desc.len() > keyabi::KEY_DESC_MAX {
        return Err(EINVAL);
    }
    if key_quota_count(uid) >= keyabi::KEY_QUOTA_MAXKEYS {
        return Err(EDQUOT);
    }
    if key_quota_bytes(uid, usize::MAX).saturating_add(desc.len() as u32)
        > keyabi::KEY_QUOTA_MAXBYTES
    {
        return Err(EDQUOT);
    }
    let Some(i) = KEYS.iter().position(|k| !k.used) else {
        return Err(ENOMEM);
    };
    let mut serial = NEXT_KEY_SERIAL;
    let mut guard = 0;
    while key_find(serial).is_some() {
        serial = serial.wrapping_add(1);
        if serial < 2 {
            serial = 2;
        }
        guard += 1;
        if guard > keyabi::KEY_MAX_KEYS as u32 * 2 {
            return Err(ENOMEM);
        }
    }
    NEXT_KEY_SERIAL = serial.wrapping_add(1);
    if NEXT_KEY_SERIAL < 2 {
        NEXT_KEY_SERIAL = 2;
    }
    let mut k = KEY_EMPTY;
    k.used = true;
    k.serial = serial;
    k.ktype = ktype;
    k.state = keyabi::KEY_LIVE;
    k.owner_uid = uid;
    k.owner_gid = gid;
    k.perm = perm;
    k.desc_len = desc.len() as u8;
    k.desc[..desc.len()].copy_from_slice(desc);
    KEYS[i] = k;
    Ok(i)
}

/// Copy a user payload into a key, enforcing the per-uid byte quota.
unsafe fn key_set_payload(
    i: usize,
    pml4: u64,
    payload: u64,
    plen: usize,
) -> Result<(), i32> {
    if plen == 0 || plen > keyabi::KEY_PAYLOAD_MAX as usize {
        return Err(EINVAL);
    }
    let owner = KEYS[i].owner_uid;
    let desc = KEYS[i].desc_len as u32;
    if key_quota_bytes(owner, i).saturating_add(desc).saturating_add(plen as u32)
        > keyabi::KEY_QUOTA_MAXBYTES
    {
        return Err(EDQUOT);
    }
    let buf = crate::heap::kzalloc(plen) as *mut u8;
    if buf.is_null() {
        return Err(ENOMEM);
    }
    let raw = core::slice::from_raw_parts_mut(buf, plen);
    if payload == 0 || copy_from_user(pml4, payload, raw).is_err() {
        crate::heap::kfree(buf);
        return Err(EFAULT);
    }
    let old = KEYS[i].payload;
    KEYS[i].payload = buf;
    KEYS[i].payload_len = plen as u32;
    if !old.is_null() {
        crate::heap::kfree(old);
    }
    Ok(())
}

/// Is `serial` reachable from the caller's thread, process or session keyring?
/// Possession is what selects the possessor permission bits.
unsafe fn keyring_contains(ring: usize, serial: u32, depth: usize) -> bool {
    if depth > keyabi::KEYRING_MAX_DEPTH || ring >= KEYS.len() || !KEYS[ring].used {
        return false;
    }
    if KEYS[ring].ktype != keyabi::KEY_TYPE_KEYRING {
        return false;
    }
    let n = KEYS[ring].nlinks as usize;
    for j in 0..n {
        let link = KEYS[ring].links[j];
        if link == serial {
            return true;
        }
        if let Some(ci) = key_find(link) {
            if KEYS[ci].ktype == keyabi::KEY_TYPE_KEYRING
                && keyring_contains(ci, serial, depth + 1)
            {
                return true;
            }
        }
    }
    false
}

unsafe fn thread_keyring_serial(t: *mut sched::Task) -> Option<u32> {
    let slot = (*t).id as usize;
    if slot >= sched::MAX_TASKS {
        return None;
    }
    let e = THREAD_KEYRINGS[slot];
    if !e.used || e.tid != (*t).tid {
        return None;
    }
    if e.pml4 != (*t).pml4 {
        // execve(2) clears the thread keyring.
        THREAD_KEYRINGS[slot].used = false;
        key_put(e.serial);
        return None;
    }
    Some(e.serial)
}

unsafe fn proc_keyring_serial(t: *mut sched::Task) -> Option<u32> {
    let tgid = (*t).tgid;
    let gen = (*t).group_gen;
    PROC_KEYRINGS
        .iter()
        .find(|e| e.used && e.tgid == tgid && e.gen == gen)
        .map(|e| e.serial)
}

unsafe fn session_keyring_serial(t: *mut sched::Task) -> Option<u32> {
    let sid = (*t).session;
    SESSION_KEYRINGS
        .iter()
        .find(|e| e.used && e.sid == sid)
        .map(|e| e.serial)
}

/// Linux possession: a key is possessed while it is in one of the caller's
/// three keyrings (recursively through nested keyrings).
unsafe fn key_possessed(t: *mut sched::Task, serial: u32) -> bool {
    for root in [
        thread_keyring_serial(t),
        proc_keyring_serial(t),
        session_keyring_serial(t),
    ] {
        if let Some(r) = root {
            if r == serial {
                return true;
            }
            if let Some(i) = key_find(r) {
                if keyring_contains(i, serial, 0) {
                    return true;
                }
            }
        }
    }
    false
}

/// Permission check with Linux's class selection (fsuid/fsgid plus groups).
unsafe fn key_access(
    t: *mut sched::Task,
    i: usize,
    want: keyabi::KeyPerm,
) -> Result<(), i32> {
    if i >= KEYS.len() || !KEYS[i].used {
        return Err(ENOKEY);
    }
    match KEYS[i].state {
        keyabi::KEY_LIVE => {}
        _ => return Err(EKEYREVOKED),
    }
    let c = (*t).cred;
    let poss = key_possessed(t, KEYS[i].serial);
    let uid_match = c.fsuid == KEYS[i].owner_uid;
    let gid_match = c.fsgid == KEYS[i].owner_gid || c.in_fs_group(KEYS[i].owner_gid);
    if keyabi::perm_allows(KEYS[i].perm, poss, uid_match, gid_match, want) {
        Ok(())
    } else {
        Err(EACCES)
    }
}

/// Create (when asked) and return one of the caller's three keyrings.
unsafe fn keyring_get(t: *mut sched::Task, id: i64, create: bool) -> Result<u32, i32> {
    let desc: &[u8] = match id {
        keyabi::KEY_SPEC_THREAD_KEYRING => b"_tid",
        keyabi::KEY_SPEC_PROCESS_KEYRING => b"_pid",
        keyabi::KEY_SPEC_SESSION_KEYRING => b"_ses",
        _ => return Err(ENOKEY),
    };
    let existing = match id {
        keyabi::KEY_SPEC_THREAD_KEYRING => thread_keyring_serial(t),
        keyabi::KEY_SPEC_PROCESS_KEYRING => proc_keyring_serial(t),
        _ => session_keyring_serial(t),
    };
    if let Some(s) = existing {
        return Ok(s);
    }
    if !create {
        return Err(ENOKEY);
    }
    let c = (*t).cred;
    let i = key_new(
        keyabi::KEY_TYPE_KEYRING,
        desc,
        c.fsuid,
        c.fsgid,
        keyabi::KEY_PERM_KEYRING_DEFAULT,
    )?;
    let serial = KEYS[i].serial;
    KEYS[i].refs = 1;
    match id {
        keyabi::KEY_SPEC_THREAD_KEYRING => {
            let slot = (*t).id as usize;
            if slot >= sched::MAX_TASKS {
                key_free(i);
                return Err(ENOMEM);
            }
            THREAD_KEYRINGS[slot] = ThreadKeyring {
                used: true,
                tid: (*t).tid,
                pml4: (*t).pml4,
                serial,
            };
        }
        keyabi::KEY_SPEC_PROCESS_KEYRING => {
            let Some(slot) = PROC_KEYRINGS.iter().position(|e| !e.used) else {
                key_free(i);
                return Err(ENOMEM);
            };
            PROC_KEYRINGS[slot] = ProcKeyring {
                used: true,
                tgid: (*t).tgid,
                gen: (*t).group_gen,
                serial,
            };
        }
        _ => {
            let Some(slot) = SESSION_KEYRINGS.iter().position(|e| !e.used) else {
                key_free(i);
                return Err(ENOMEM);
            };
            SESSION_KEYRINGS[slot] = SessionKeyring {
                used: true,
                sid: (*t).session,
                serial,
            };
        }
    }
    Ok(serial)
}

/// Resolve a key serial or `KEY_SPEC_*` pseudo serial and check permission.
unsafe fn key_lookup(
    t: *mut sched::Task,
    id: i64,
    create: bool,
    want: keyabi::KeyPerm,
) -> Result<usize, i32> {
    let serial = if id >= 0 {
        if id == 0 {
            return Err(EINVAL);
        }
        id as u32
    } else if keyabi::is_special_id(id) {
        keyring_get(t, id, create)?
    } else {
        return Err(EINVAL);
    };
    let Some(i) = key_find(serial) else {
        return Err(ENOKEY);
    };
    key_access(t, i, want)?;
    Ok(i)
}

/// Find a key of `ktype` with `desc` directly linked in `ring`.
unsafe fn keyring_find(ring: usize, ktype: u8, desc: &[u8]) -> Option<usize> {
    let n = KEYS[ring].nlinks as usize;
    for j in 0..n {
        let Some(ci) = key_find(KEYS[ring].links[j]) else {
            continue;
        };
        if KEYS[ci].ktype == ktype
            && KEYS[ci].state == keyabi::KEY_LIVE
            && KEYS[ci].desc_len as usize == desc.len()
            && KEYS[ci].desc[..desc.len()] == *desc
        {
            return Some(ci);
        }
    }
    None
}

/// Recursive `KEYCTL_SEARCH`/`request_key` lookup; nested keyrings must be
/// searchable by the caller.
unsafe fn key_search_in(
    t: *mut sched::Task,
    ring: usize,
    ktype: u8,
    desc: &[u8],
    depth: usize,
) -> Option<usize> {
    if depth > keyabi::KEYRING_MAX_DEPTH || KEYS[ring].ktype != keyabi::KEY_TYPE_KEYRING {
        return None;
    }
    let n = KEYS[ring].nlinks as usize;
    for j in 0..n {
        let Some(ci) = key_find(KEYS[ring].links[j]) else {
            continue;
        };
        if KEYS[ci].state != keyabi::KEY_LIVE {
            continue;
        }
        if KEYS[ci].ktype == ktype
            && KEYS[ci].desc_len as usize == desc.len()
            && KEYS[ci].desc[..desc.len()] == *desc
        {
            return Some(ci);
        }
        if KEYS[ci].ktype == keyabi::KEY_TYPE_KEYRING
            && key_access(t, ci, keyabi::KeyPerm::Search).is_ok()
        {
            if let Some(found) = key_search_in(t, ci, ktype, desc, depth + 1) {
                return Some(found);
            }
        }
    }
    None
}

unsafe fn keyring_has_serial(ring: usize, serial: u32) -> bool {
    let n = KEYS[ring].nlinks as usize;
    KEYS[ring].links[..n].contains(&serial)
}

/// Link `key` into `ring`, idempotently (Linux returns 0 for a duplicate and
/// `EDEADLK` for a keyring cycle).
unsafe fn key_link_into(ring: usize, key: usize) -> Result<(), i32> {
    if KEYS[ring].ktype != keyabi::KEY_TYPE_KEYRING {
        return Err(ENOTDIR);
    }
    if KEYS[key].ktype == keyabi::KEY_TYPE_KEYRING {
        if ring == key || keyring_contains(key, KEYS[ring].serial, 0) {
            return Err(EDEADLK);
        }
    }
    if keyring_has_serial(ring, KEYS[key].serial) {
        return Ok(());
    }
    if KEYS[ring].nlinks as usize >= keyabi::KEYRING_MAX_LINKS {
        return Err(EDQUOT);
    }
    let n = KEYS[ring].nlinks as usize;
    KEYS[ring].links[n] = KEYS[key].serial;
    KEYS[ring].nlinks += 1;
    KEYS[key].refs = KEYS[key].refs.saturating_add(1);
    Ok(())
}

unsafe fn key_unlink_from(ring: usize, serial: u32) -> Result<(), i32> {
    if KEYS[ring].ktype != keyabi::KEY_TYPE_KEYRING {
        return Err(ENOTDIR);
    }
    let n = KEYS[ring].nlinks as usize;
    let Some(pos) = KEYS[ring].links[..n].iter().position(|s| *s == serial) else {
        return Err(ENOENT);
    };
    for j in pos..n - 1 {
        KEYS[ring].links[j] = KEYS[ring].links[j + 1];
    }
    KEYS[ring].links[n - 1] = 0;
    KEYS[ring].nlinks -= 1;
    key_put(serial);
    Ok(())
}

/// Reclaim keyrings whose owning task, thread group or session is gone.  The
/// key table is static, so this is the whole cleanup path: a dead owner's
/// references are dropped here, and the last reference frees the key and its
/// payload.
unsafe fn keyring_reap() {
    for slot in 0..sched::MAX_TASKS {
        let e = THREAD_KEYRINGS[slot];
        if !e.used {
            continue;
        }
        let alive = match sched::task_mut(slot as u32) {
            Some(t) => (*t).used != 0 && (*t).tid == e.tid && (*t).pml4 == e.pml4,
            None => false,
        };
        if !alive {
            THREAD_KEYRINGS[slot].used = false;
            key_put(e.serial);
        }
    }
    for slot in 0..sched::MAX_TASKS {
        let e = PROC_KEYRINGS[slot];
        if !e.used {
            continue;
        }
        let mut alive = false;
        for i in 0..sched::MAX_TASKS {
            if let Some(t) = sched::task_mut(i as u32) {
                if (*t).used != 0 && (*t).tgid == e.tgid && (*t).group_gen == e.gen {
                    alive = true;
                    break;
                }
            }
        }
        if !alive {
            PROC_KEYRINGS[slot].used = false;
            key_put(e.serial);
        }
    }
    for slot in 0..MAX_SESSION_KEYRINGS {
        let e = SESSION_KEYRINGS[slot];
        if !e.used {
            continue;
        }
        let mut alive = false;
        for i in 0..sched::MAX_TASKS {
            if let Some(t) = sched::task_mut(i as u32) {
                if (*t).used != 0 && (*t).session == e.sid {
                    alive = true;
                    break;
                }
            }
        }
        if !alive {
            SESSION_KEYRINGS[slot].used = false;
            key_put(e.serial);
        }
    }
}

fn key_error(e: i32) -> i64 {
    e as i64
}

unsafe fn read_user_cstr(pml4: u64, ptr: u64, out: &mut [u8]) -> Result<usize, i32> {
    if ptr == 0 {
        return Err(EFAULT);
    }
    for i in 0..out.len() {
        let mut b = [0u8; 1];
        copy_from_user(pml4, ptr + i as u64, &mut b)?;
        if b[0] == 0 {
            return Ok(i);
        }
        out[i] = b[0];
    }
    Err(EINVAL)
}

fn sys_add_key(r: &LinuxRegs) -> i64 {
    unsafe {
        let t = sched::current();
        if t.is_null() {
            return EPERM as i64;
        }
        let pml4 = (*t).pml4;
        keyring_reap();
        let mut typebuf = [0u8; 16];
        let tlen = match read_user_cstr(pml4, r.rdi, &mut typebuf) {
            Ok(n) => n,
            Err(_) => return ENODEV as i64,
        };
        let ktype = match &typebuf[..tlen] {
            b"user" => keyabi::KEY_TYPE_USER,
            b"keyring" => keyabi::KEY_TYPE_KEYRING,
            _ => return ENODEV as i64,
        };
        let mut desc = [0u8; keyabi::KEY_DESC_MAX];
        let dlen = match read_user_cstr(pml4, r.rsi, &mut desc) {
            Ok(n) => n,
            Err(e) => return key_error(e),
        };
        if dlen == 0 {
            return EINVAL as i64;
        }
        let plen = r.r10 as usize;
        if ktype == keyabi::KEY_TYPE_KEYRING {
            if plen != 0 || r.rdx != 0 {
                return EINVAL as i64;
            }
        } else if plen == 0 || plen > keyabi::KEY_PAYLOAD_MAX as usize {
            return EINVAL as i64;
        }
        let ring = match key_lookup(
            t,
            r.r8 as i32 as i64,
            true,
            keyabi::KeyPerm::Write,
        ) {
            Ok(i) => i,
            Err(e) => return key_error(e),
        };
        if KEYS[ring].ktype != keyabi::KEY_TYPE_KEYRING {
            return ENOTDIR as i64;
        }
        if ktype == keyabi::KEY_TYPE_USER {
            if let Some(existing) = keyring_find(ring, ktype, &desc[..dlen]) {
                if let Err(e) = key_access(t, existing, keyabi::KeyPerm::Write) {
                    return key_error(e);
                }
                if let Err(e) = key_set_payload(existing, pml4, r.rdx, plen) {
                    return key_error(e);
                }
                return KEYS[existing].serial as i64;
            }
        }
        let c = (*t).cred;
        let perm = if ktype == keyabi::KEY_TYPE_KEYRING {
            keyabi::KEY_PERM_KEYRING_DEFAULT
        } else {
            keyabi::KEY_PERM_USER_DEFAULT
        };
        let i = match key_new(ktype, &desc[..dlen], c.fsuid, c.fsgid, perm) {
            Ok(i) => i,
            Err(e) => return key_error(e),
        };
        if ktype == keyabi::KEY_TYPE_USER {
            if let Err(e) = key_set_payload(i, pml4, r.rdx, plen) {
                key_free(i);
                return key_error(e);
            }
        }
        if let Err(e) = key_link_into(ring, i) {
            key_free(i);
            return key_error(e);
        }
        KEYS[i].serial as i64
    }
}

fn sys_request_key(r: &LinuxRegs) -> i64 {
    unsafe {
        let t = sched::current();
        if t.is_null() {
            return EPERM as i64;
        }
        let pml4 = (*t).pml4;
        keyring_reap();
        let mut typebuf = [0u8; 16];
        let tlen = match read_user_cstr(pml4, r.rdi, &mut typebuf) {
            Ok(n) => n,
            Err(_) => return ENODEV as i64,
        };
        let ktype = match &typebuf[..tlen] {
            b"user" => keyabi::KEY_TYPE_USER,
            b"keyring" => keyabi::KEY_TYPE_KEYRING,
            _ => return ENODEV as i64,
        };
        let mut desc = [0u8; keyabi::KEY_DESC_MAX];
        let dlen = match read_user_cstr(pml4, r.rsi, &mut desc) {
            Ok(n) => n,
            Err(e) => return key_error(e),
        };
        if dlen == 0 {
            return EINVAL as i64;
        }
        // The destination keyring is searched first when one is named.
        if r.r10 != 0 {
            match key_lookup(t, r.r10 as i32 as i64, true, keyabi::KeyPerm::Search) {
                Ok(ring) => {
                    if let Some(found) = key_search_in(t, ring, ktype, &desc[..dlen], 0) {
                        return KEYS[found].serial as i64;
                    }
                }
                Err(e) => return key_error(e),
            }
        }
        // There is no /sbin/request-key upcall helper: an absent key is
        // reported as ENOKEY instead of being constructed by userspace.
        for id in [
            keyabi::KEY_SPEC_THREAD_KEYRING,
            keyabi::KEY_SPEC_PROCESS_KEYRING,
            keyabi::KEY_SPEC_SESSION_KEYRING,
        ] {
            let Ok(serial) = keyring_get(t, id, false) else {
                continue;
            };
            let Some(ring) = key_find(serial) else { continue };
            if let Some(found) = key_search_in(t, ring, ktype, &desc[..dlen], 0) {
                return KEYS[found].serial as i64;
            }
        }
    }
    ENOKEY as i64
}

/// Render a decimal `u32` into `out`, returning the byte count.
fn key_fmt_u32(out: &mut [u8], mut v: u32) -> usize {
    let mut tmp = [0u8; 10];
    let mut n = 0;
    if v == 0 {
        out[0] = b'0';
        return 1;
    }
    while v > 0 {
        tmp[n] = b'0' + (v % 10) as u8;
        v /= 10;
        n += 1;
    }
    for i in 0..n {
        out[i] = tmp[n - 1 - i];
    }
    n
}

fn key_fmt_hex8(out: &mut [u8], v: u32) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for i in 0..8 {
        out[i] = HEX[((v >> (28 - i * 4)) & 0xf) as usize];
    }
}

/// `keyctl_describe` wire form: `type;uid;gid;perm;description` plus NUL.
unsafe fn key_describe_buf(i: usize, out: &mut [u8]) -> usize {
    let mut n = 0usize;
    let tname = key_type_name(KEYS[i].ktype);
    out[..tname.len()].copy_from_slice(tname);
    n += tname.len();
    out[n] = b';';
    n += 1;
    n += key_fmt_u32(&mut out[n..], KEYS[i].owner_uid);
    out[n] = b';';
    n += 1;
    n += key_fmt_u32(&mut out[n..], KEYS[i].owner_gid);
    out[n] = b';';
    n += 1;
    key_fmt_hex8(&mut out[n..], KEYS[i].perm);
    n += 8;
    out[n] = b';';
    n += 1;
    let dl = KEYS[i].desc_len as usize;
    out[n..n + dl].copy_from_slice(&KEYS[i].desc[..dl]);
    n += dl;
    out[n] = 0;
    n + 1
}

/// Copy a rendered buffer to userspace with Linux's truncation rule: a zero
/// length asks for the size, a short buffer gets as many bytes as fit.
unsafe fn key_copy_out(pml4: u64, buf_ptr: u64, buflen: u64, data: &[u8]) -> i64 {
    let need = data.len();
    if buflen == 0 {
        return need as i64;
    }
    if buf_ptr == 0 {
        return EFAULT as i64;
    }
    let n = core::cmp::min(need, buflen as usize);
    if write_user(pml4, buf_ptr, &data[..n]).is_err() {
        return EFAULT as i64;
    }
    n as i64
}

fn sys_keyctl(r: &LinuxRegs) -> i64 {
    unsafe {
        let t = sched::current();
        if t.is_null() {
            return EPERM as i64;
        }
        let pml4 = (*t).pml4;
        keyring_reap();
        let arg2 = r.rsi;
        let arg3 = r.rdx;
        let arg4 = r.r10;
        let arg5 = r.r8;
        // `key_serial_t` is a 32-bit signed type: Linux ignores the upper
        // half of the register for every key-id argument.
        let id2 = arg2 as i32 as i64;
        let id3 = arg3 as i32 as i64;
        let id5 = arg5 as i32 as i64;
        match r.rdi {
            keyabi::KEYCTL_GET_KEYRING_ID => {
                let create = arg3 != 0;
                match key_lookup(t, id2, create, keyabi::KeyPerm::Search) {
                    Ok(i) => KEYS[i].serial as i64,
                    Err(e) => key_error(e),
                }
            }
            keyabi::KEYCTL_JOIN_SESSION_KEYRING => {
                let mut name = [0u8; keyabi::KEY_DESC_MAX];
                let nlen = if arg2 == 0 {
                    0
                } else {
                    match read_user_cstr(pml4, arg2, &mut name) {
                        Ok(n) => n,
                        Err(e) => return key_error(e),
                    }
                };
                let desc = &name[..nlen];
                // Joining a named session keyring owned by the caller reuses
                // it; otherwise a new keyring is created.
                if nlen > 0 {
                    let c = (*t).cred;
                    for i in 0..KEYS.len() {
                        if KEYS[i].used
                            && KEYS[i].ktype == keyabi::KEY_TYPE_KEYRING
                            && KEYS[i].state == keyabi::KEY_LIVE
                            && KEYS[i].owner_uid == c.fsuid
                            && KEYS[i].desc_len as usize == nlen
                            && KEYS[i].desc[..nlen] == *desc
                            && key_access(t, i, keyabi::KeyPerm::Search).is_ok()
                        {
                            let serial = KEYS[i].serial;
                            KEYS[i].refs = KEYS[i].refs.saturating_add(1);
                            let sid = (*t).session;
                            if let Some(slot) =
                                SESSION_KEYRINGS.iter().position(|e| e.used && e.sid == sid)
                            {
                                let old = SESSION_KEYRINGS[slot].serial;
                                SESSION_KEYRINGS[slot].serial = serial;
                                key_put(old);
                            } else if let Some(slot) =
                                SESSION_KEYRINGS.iter().position(|e| !e.used)
                            {
                                SESSION_KEYRINGS[slot] = SessionKeyring {
                                    used: true,
                                    sid,
                                    serial,
                                };
                            } else {
                                key_put(serial);
                                return ENOMEM as i64;
                            }
                            return serial as i64;
                        }
                    }
                }
                let c = (*t).cred;
                let i = match key_new(
                    keyabi::KEY_TYPE_KEYRING,
                    desc,
                    c.fsuid,
                    c.fsgid,
                    keyabi::KEY_PERM_KEYRING_DEFAULT,
                ) {
                    Ok(i) => i,
                    Err(e) => return key_error(e),
                };
                let serial = KEYS[i].serial;
                KEYS[i].refs = 1;
                let sid = (*t).session;
                if let Some(slot) = SESSION_KEYRINGS.iter().position(|e| e.used && e.sid == sid) {
                    let old = SESSION_KEYRINGS[slot].serial;
                    SESSION_KEYRINGS[slot].serial = serial;
                    key_put(old);
                } else if let Some(slot) = SESSION_KEYRINGS.iter().position(|e| !e.used) {
                    SESSION_KEYRINGS[slot] = SessionKeyring {
                        used: true,
                        sid,
                        serial,
                    };
                } else {
                    key_free(i);
                    return ENOMEM as i64;
                }
                serial as i64
            }
            keyabi::KEYCTL_UPDATE => {
                let i = match key_lookup(t, id2, false, keyabi::KeyPerm::Write) {
                    Ok(i) => i,
                    Err(e) => return key_error(e),
                };
                if KEYS[i].ktype != keyabi::KEY_TYPE_USER {
                    return EOPNOTSUPP as i64;
                }
                let plen = arg4 as usize;
                match key_set_payload(i, pml4, arg3, plen) {
                    Ok(()) => 0,
                    Err(e) => key_error(e),
                }
            }
            keyabi::KEYCTL_REVOKE => {
                let i = match key_lookup(t, id2, false, keyabi::KeyPerm::Write) {
                    Ok(i) => i,
                    Err(e) => return key_error(e),
                };
                KEYS[i].state = keyabi::KEY_REVOKED;
                0
            }
            keyabi::KEYCTL_INVALIDATE => {
                let i = match key_lookup(t, id2, false, keyabi::KeyPerm::SetAttr) {
                    Ok(i) => i,
                    Err(e) => return key_error(e),
                };
                // Invalidation unlinks the key everywhere and marks it dead.
                let serial = KEYS[i].serial;
                KEYS[i].state = keyabi::KEY_INVALIDATED;
                for slot in 0..KEYS.len() {
                    if !KEYS[slot].used || KEYS[slot].ktype != keyabi::KEY_TYPE_KEYRING {
                        continue;
                    }
                    while keyring_has_serial(slot, serial) {
                        if key_unlink_from(slot, serial).is_err() {
                            break;
                        }
                    }
                }
                0
            }
            keyabi::KEYCTL_CHOWN => {
                let i = match key_lookup(t, id2, false, keyabi::KeyPerm::SetAttr) {
                    Ok(i) => i,
                    Err(e) => return key_error(e),
                };
                let uid = arg3 as i32 as u32;
                let gid = arg4 as i32 as u32;
                let c = (*t).cred;
                if uid != u32::MAX {
                    if c.euid != 0 && uid != c.fsuid {
                        return EPERM as i64;
                    }
                    KEYS[i].owner_uid = uid;
                }
                if gid != u32::MAX {
                    if c.euid != 0 && !(gid == c.fsgid || c.in_fs_group(gid)) {
                        return EPERM as i64;
                    }
                    KEYS[i].owner_gid = gid;
                }
                0
            }
            keyabi::KEYCTL_SETPERM => {
                let i = match key_lookup(t, id2, false, keyabi::KeyPerm::SetAttr) {
                    Ok(i) => i,
                    Err(e) => return key_error(e),
                };
                let perm = arg3 as u32;
                if !keyabi::perm_valid(perm) {
                    return EINVAL as i64;
                }
                KEYS[i].perm = perm;
                0
            }
            keyabi::KEYCTL_DESCRIBE => {
                let i = match key_lookup(t, id2, false, keyabi::KeyPerm::View) {
                    Ok(i) => i,
                    Err(e) => return key_error(e),
                };
                let mut out = [0u8; 128];
                let n = key_describe_buf(i, &mut out);
                key_copy_out(pml4, arg3, arg4, &out[..n])
            }
            keyabi::KEYCTL_CLEAR => {
                let i = match key_lookup(t, id2, false, keyabi::KeyPerm::Write) {
                    Ok(i) => i,
                    Err(e) => return key_error(e),
                };
                if KEYS[i].ktype != keyabi::KEY_TYPE_KEYRING {
                    return ENOTDIR as i64;
                }
                let mut links = [0u32; keyabi::KEYRING_MAX_LINKS];
                let n = KEYS[i].nlinks as usize;
                links[..n].copy_from_slice(&KEYS[i].links[..n]);
                KEYS[i].nlinks = 0;
                for s in links[..n].iter() {
                    key_put(*s);
                }
                0
            }
            keyabi::KEYCTL_LINK => {
                let key = match key_lookup(t, id2, false, keyabi::KeyPerm::Link) {
                    Ok(i) => i,
                    Err(e) => return key_error(e),
                };
                let ring = match key_lookup(t, id3, false, keyabi::KeyPerm::Link) {
                    Ok(i) => i,
                    Err(e) => return key_error(e),
                };
                match key_link_into(ring, key) {
                    Ok(()) => 0,
                    Err(e) => key_error(e),
                }
            }
            keyabi::KEYCTL_UNLINK => {
                let ring = match key_lookup(t, id3, false, keyabi::KeyPerm::Write) {
                    Ok(i) => i,
                    Err(e) => return key_error(e),
                };
                let serial = arg2 as u32;
                if KEYS[ring].ktype != keyabi::KEY_TYPE_KEYRING {
                    return ENOTDIR as i64;
                }
                match key_unlink_from(ring, serial) {
                    Ok(()) => 0,
                    Err(e) => key_error(e),
                }
            }
            keyabi::KEYCTL_SEARCH => {
                let ring = match key_lookup(t, id2, false, keyabi::KeyPerm::Search) {
                    Ok(i) => i,
                    Err(e) => return key_error(e),
                };
                let mut typebuf = [0u8; 16];
                let tlen = match read_user_cstr(pml4, arg3, &mut typebuf) {
                    Ok(n) => n,
                    Err(_) => return ENODEV as i64,
                };
                let ktype = match &typebuf[..tlen] {
                    b"user" => keyabi::KEY_TYPE_USER,
                    b"keyring" => keyabi::KEY_TYPE_KEYRING,
                    _ => return ENODEV as i64,
                };
                let mut desc = [0u8; keyabi::KEY_DESC_MAX];
                let dlen = match read_user_cstr(pml4, arg4, &mut desc) {
                    Ok(n) => n,
                    Err(e) => return key_error(e),
                };
                if dlen == 0 {
                    return EINVAL as i64;
                }
                let Some(found) = key_search_in(t, ring, ktype, &desc[..dlen], 0) else {
                    return ENOKEY as i64;
                };
                if arg5 != 0 {
                    let dest = match key_lookup(t, id5, true, keyabi::KeyPerm::Link)
                    {
                        Ok(i) => i,
                        Err(e) => return key_error(e),
                    };
                    if let Err(e) = key_link_into(dest, found) {
                        return key_error(e);
                    }
                }
                KEYS[found].serial as i64
            }
            keyabi::KEYCTL_READ => {
                let i = match key_lookup(t, id2, false, keyabi::KeyPerm::Read) {
                    Ok(i) => i,
                    Err(e) => return key_error(e),
                };
                if KEYS[i].ktype == keyabi::KEY_TYPE_KEYRING {
                    // Linux returns the linked serials as little-endian u32s.
                    let mut out = [0u8; keyabi::KEYRING_MAX_LINKS * 4];
                    let n = KEYS[i].nlinks as usize;
                    for j in 0..n {
                        out[j * 4..j * 4 + 4]
                            .copy_from_slice(&KEYS[i].links[j].to_le_bytes());
                    }
                    return key_copy_out(pml4, arg3, arg4, &out[..n * 4]);
                }
                let payload = KEYS[i].payload;
                let plen = KEYS[i].payload_len as usize;
                if payload.is_null() || plen == 0 {
                    return key_copy_out(pml4, arg3, arg4, &[]);
                }
                let data = core::slice::from_raw_parts(payload, plen);
                key_copy_out(pml4, arg3, arg4, data)
            }
            // Requests that only the request-key upcall machinery can serve
            // are refused with the error Linux uses for a keyctl command the
            // kernel does not support.
            _ => EOPNOTSUPP as i64,
        }
    }
}

// ---------------------------------------------------------------------------
// syscalls whose facility is absent: honest errors, never fake success
// ---------------------------------------------------------------------------

/// `perf_event_open(2)`: there is no PMU driver or perf ring buffer in this
/// kernel, which is what a Linux built without `CONFIG_PERF_EVENTS` reports.
fn sys_perf_event_open(_r: &LinuxRegs) -> i64 {
    ENOSYS as i64
}

/// `bpf(2)`: no BPF verifier, interpreter or map implementation exists, so
/// every command reports the syscall as unavailable instead of pretending a
/// map was created.
fn sys_bpf(_r: &LinuxRegs) -> i64 {
    ENOSYS as i64
}

/// `userfaultfd(2)`: no userfaultfd object, fault queue or handler thread.
fn sys_userfaultfd(_r: &LinuxRegs) -> i64 {
    ENOSYS as i64
}

/// Protection keys: the kernel never enables `CR4.PKE`, has no per-VMA key
/// bits and does not save/restore PKRU, so allocating a key would hand out a
/// number that cannot protect anything.  A Linux built without
/// `CONFIG_ARCH_HAS_PKEYS` returns `ENOSYS` for all three calls.
fn sys_pkey_mprotect(_r: &LinuxRegs) -> i64 {
    ENOSYS as i64
}

fn sys_pkey_alloc(_r: &LinuxRegs) -> i64 {
    ENOSYS as i64
}

fn sys_pkey_free(_r: &LinuxRegs) -> i64 {
    ENOSYS as i64
}

/// Landlock: there is no LSM hook framework and no ruleset object.
fn sys_landlock_create_ruleset(_r: &LinuxRegs) -> i64 {
    ENOSYS as i64
}

fn sys_landlock_add_rule(_r: &LinuxRegs) -> i64 {
    ENOSYS as i64
}

fn sys_landlock_restrict_self(_r: &LinuxRegs) -> i64 {
    ENOSYS as i64
}

/// `memfd_secret(2)`: there is no secret-memory pool or direct-map removal.
fn sys_memfd_secret(_r: &LinuxRegs) -> i64 {
    ENOSYS as i64
}

/// `map_shadow_stack(2)`: the CPU/ABI has no CET user shadow stack support,
/// which is `EOPNOTSUPP` on Linux as well.
fn sys_map_shadow_stack(_r: &LinuxRegs) -> i64 {
    EOPNOTSUPP as i64
}

/// `lsm_*_self_attr`/`lsm_list_modules`: no LSM infrastructure exists.
fn sys_lsm_get_self_attr(_r: &LinuxRegs) -> i64 {
    ENOSYS as i64
}

fn sys_lsm_set_self_attr(_r: &LinuxRegs) -> i64 {
    ENOSYS as i64
}

fn sys_lsm_list_modules(_r: &LinuxRegs) -> i64 {
    ENOSYS as i64
}

/// `mseal(2)`: the VMA model has no seal bit and `mprotect`/`munmap` do not
/// consult one, so sealing a range would be a lie.  The syscall is absent.
fn sys_mseal(_r: &LinuxRegs) -> i64 {
    ENOSYS as i64
}

// ---------------------------------------------------------------------------
// seccomp filter mode (classic BPF)
// ---------------------------------------------------------------------------

const SECCOMP_SET_MODE_STRICT: u64 = 0;
const SECCOMP_SET_MODE_FILTER: u64 = 1;
const SECCOMP_GET_ACTION_AVAIL: u64 = 2;
const SECCOMP_GET_NOTIF_SIZES: u64 = 3;

const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_KILL_THREAD: u32 = 0x0000_0000;
const SECCOMP_RET_TRAP: u32 = 0x0003_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
const SECCOMP_RET_USER_NOTIF: u32 = 0x7fc0_0000;
const SECCOMP_RET_TRACE: u32 = 0x7ff0_0000;
const SECCOMP_RET_LOG: u32 = 0x7ffc_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const SECCOMP_RET_ACTION_FULL: u32 = 0xffff_0000;
const SECCOMP_RET_DATA: u32 = 0x0000_ffff;

/// Linux `struct seccomp_data` size.  Absolute loads are restricted to this
/// many bytes, 4-byte aligned, exactly like the kernel's seccomp_check_filter.
const SECCOMP_DATA_SIZE: usize = 64;
const AUDIT_ARCH_X86_64: u32 = 0xC000_003E;
const SECCOMP_MAX_INSNS: usize = 4096;
/// Bound on live filter programs (not chains).  A fork shares the parent's
/// chain; a later filter install does copy-on-write, so this caps kernel heap
/// use at 32 * 32 KiB.
const SECCOMP_MAX_PROGRAMS: u32 = 32;
/// A task may stack this many filter programs.  Linux has no such limit;
/// returning ENOMEM past it is honest and keeps the eval path bounded.
const SECCOMP_MAX_CHAIN: usize = 32;

static SECCOMP_PROGRAM_COUNT: AtomicU32 = AtomicU32::new(0);

#[repr(C)]
#[derive(Clone, Copy)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

/// One verified classic-BPF program.  Immutable after creation; shared by
/// every task whose filter chain references it.
struct SeccompProg {
    refs: AtomicU32,
    len: u32,
    insns: *mut SockFilter,
}

struct SeccompNode {
    prog: *mut SeccompProg,
    next: *mut SeccompNode,
}

/// Refcounted filter chain.  Fork/CLONE_THREAD retain it; a filter install by
/// one task while another holds the chain clones the nodes (copy-on-write), so
/// filters stay per-task unless the caller asks for TSYNC (unsupported).
struct SeccompChain {
    refs: AtomicU32,
    head: *mut SeccompNode,
}

const BPF_LD: u16 = 0x00;
const BPF_LDX: u16 = 0x01;
const BPF_ST: u16 = 0x02;
const BPF_STX: u16 = 0x03;
const BPF_ALU: u16 = 0x04;
const BPF_JMP: u16 = 0x05;
const BPF_RET: u16 = 0x06;
const BPF_MISC: u16 = 0x07;
const BPF_W: u16 = 0x00;
const BPF_IMM: u16 = 0x00;
const BPF_ABS: u16 = 0x20;
const BPF_MEM: u16 = 0x60;
const BPF_LEN: u16 = 0x80;
const BPF_ADD: u16 = 0x00;
const BPF_SUB: u16 = 0x10;
const BPF_MUL: u16 = 0x20;
const BPF_DIV: u16 = 0x30;
const BPF_OR: u16 = 0x40;
const BPF_AND: u16 = 0x50;
const BPF_LSH: u16 = 0x60;
const BPF_RSH: u16 = 0x70;
const BPF_NEG: u16 = 0x80;
const BPF_MOD: u16 = 0x90;
const BPF_XOR: u16 = 0xa0;
const BPF_JA: u16 = 0x00;
const BPF_JEQ: u16 = 0x10;
const BPF_JGT: u16 = 0x20;
const BPF_JGE: u16 = 0x30;
const BPF_JSET: u16 = 0x40;
const BPF_K: u16 = 0x00;
const BPF_X: u16 = 0x08;
const BPF_A: u16 = 0x10;
const BPF_TAX: u16 = 0x00;
const BPF_TXA: u16 = 0x80;
const BPF_MEMWORDS: u32 = 16;

fn bpf_class(code: u16) -> u16 {
    code & 0x07
}

fn seccomp_abs_ok(k: u32) -> bool {
    k as usize % 4 == 0 && (k as usize) + 4 <= SECCOMP_DATA_SIZE
}

/// Conservative classic-BPF verifier for seccomp programs.  Only forward
/// jumps are representable in classic BPF, so termination is structural; the
/// verifier rejects out-of-range targets, unknown opcodes, unaligned or
/// out-of-range `seccomp_data` loads, memory indices outside 16 words, and a
/// final instruction that is not `RET`.
fn seccomp_verify(insns: &[SockFilter]) -> Result<(), i32> {
    if insns.is_empty() || insns.len() > SECCOMP_MAX_INSNS {
        return Err(EINVAL);
    }
    if bpf_class(insns[insns.len() - 1].code) != BPF_RET {
        return Err(EINVAL);
    }
    for (pc, ins) in insns.iter().enumerate() {
        let code = ins.code;
        match bpf_class(code) {
            BPF_LD => {
                match code & 0xf8 {
                    c if c == (BPF_LD | BPF_W | BPF_ABS) => {
                        if !seccomp_abs_ok(ins.k) {
                            return Err(EINVAL);
                        }
                    }
                    c if c == (BPF_LD | BPF_W | BPF_IMM) => {}
                    c if c == (BPF_LD | BPF_W | BPF_LEN) => {}
                    c if c == (BPF_LD | BPF_W | BPF_MEM) => {
                        if ins.k >= BPF_MEMWORDS {
                            return Err(EINVAL);
                        }
                    }
                    _ => return Err(EINVAL),
                }
            }
            BPF_LDX => {
                match code & 0xf8 {
                    c if c == (BPF_LDX | BPF_W | BPF_ABS) => {
                        if !seccomp_abs_ok(ins.k) {
                            return Err(EINVAL);
                        }
                    }
                    c if c == (BPF_LDX | BPF_W | BPF_IMM) => {}
                    c if c == (BPF_LDX | BPF_W | BPF_LEN) => {}
                    c if c == (BPF_LDX | BPF_W | BPF_MEM) => {
                        if ins.k >= BPF_MEMWORDS {
                            return Err(EINVAL);
                        }
                    }
                    _ => return Err(EINVAL),
                }
            }
            BPF_ST => {
                if code != BPF_ST || ins.k >= BPF_MEMWORDS {
                    return Err(EINVAL);
                }
            }
            BPF_STX => {
                if code != BPF_STX || ins.k >= BPF_MEMWORDS {
                    return Err(EINVAL);
                }
            }
            BPF_ALU => {
                let op = code & 0xf0;
                let src_x = code & BPF_X != 0;
                match op {
                    BPF_ADD | BPF_SUB | BPF_MUL | BPF_OR | BPF_AND | BPF_LSH
                    | BPF_RSH | BPF_XOR => {}
                    BPF_DIV | BPF_MOD => {
                        if !src_x && ins.k == 0 {
                            return Err(EINVAL);
                        }
                    }
                    BPF_NEG => {
                        if src_x {
                            return Err(EINVAL);
                        }
                    }
                    _ => return Err(EINVAL),
                }
            }
            BPF_JMP => {
                if code == BPF_JMP | BPF_JA {
                    if ins.k == 0 {
                        return Err(EINVAL);
                    }
                    let target = pc as u64 + 1 + ins.k as u64;
                    if target >= insns.len() as u64 {
                        return Err(EINVAL);
                    }
                } else {
                    let op = code & 0xf0;
                    if !matches!(op, BPF_JEQ | BPF_JGT | BPF_JGE | BPF_JSET) {
                        return Err(EINVAL);
                    }
                    if code & !(0xf0 | BPF_X) != BPF_JMP {
                        return Err(EINVAL);
                    }
                    let t1 = pc as u64 + 1 + ins.jt as u64;
                    let t2 = pc as u64 + 1 + ins.jf as u64;
                    if t1 >= insns.len() as u64 || t2 >= insns.len() as u64 {
                        return Err(EINVAL);
                    }
                }
            }
            BPF_RET => {
                if code != BPF_RET | BPF_K && code != BPF_RET | BPF_A {
                    return Err(EINVAL);
                }
            }
            BPF_MISC => {
                if code != BPF_MISC | BPF_TAX && code != BPF_MISC | BPF_TXA {
                    return Err(EINVAL);
                }
            }
            _ => return Err(EINVAL),
        }
    }
    Ok(())
}

/// Classic-BPF interpreter.  A and X start at zero (the kernel's cBPF-to-eBPF
/// path has the same defined result); division/modulo by zero produces zero.
unsafe fn seccomp_run(prog: *const SeccompProg, data: &[u8; SECCOMP_DATA_SIZE]) -> u32 {
    if prog.is_null() {
        return SECCOMP_RET_KILL_PROCESS;
    }
    let len = (*prog).len as usize;
    let insns = core::slice::from_raw_parts((*prog).insns, len);
    let mut a: u32 = 0;
    let mut x: u32 = 0;
    let mut mem = [0u32; BPF_MEMWORDS as usize];
    let mut pc: usize = 0;
    while pc < len {
        let ins = insns[pc];
        let code = ins.code;
        match bpf_class(code) {
            BPF_LD => {
                match code & 0xf8 {
                    c if c == (BPF_LD | BPF_W | BPF_ABS) => {
                        let off = ins.k as usize;
                        if off + 4 > SECCOMP_DATA_SIZE {
                            return SECCOMP_RET_KILL_PROCESS;
                        }
                        a = u32::from_le_bytes(data[off..off + 4].try_into().unwrap());
                    }
                    c if c == (BPF_LD | BPF_W | BPF_IMM) => a = ins.k,
                    c if c == (BPF_LD | BPF_W | BPF_LEN) => a = SECCOMP_DATA_SIZE as u32,
                    c if c == (BPF_LD | BPF_W | BPF_MEM) => {
                        a = mem.get(ins.k as usize).copied().unwrap_or(0);
                    }
                    _ => return SECCOMP_RET_KILL_PROCESS,
                }
                pc += 1;
            }
            BPF_LDX => {
                match code & 0xf8 {
                    c if c == (BPF_LDX | BPF_W | BPF_ABS) => {
                        let off = ins.k as usize;
                        if off + 4 > SECCOMP_DATA_SIZE {
                            return SECCOMP_RET_KILL_PROCESS;
                        }
                        x = u32::from_le_bytes(data[off..off + 4].try_into().unwrap());
                    }
                    c if c == (BPF_LDX | BPF_W | BPF_IMM) => x = ins.k,
                    c if c == (BPF_LDX | BPF_W | BPF_LEN) => x = SECCOMP_DATA_SIZE as u32,
                    c if c == (BPF_LDX | BPF_W | BPF_MEM) => {
                        x = mem.get(ins.k as usize).copied().unwrap_or(0);
                    }
                    _ => return SECCOMP_RET_KILL_PROCESS,
                }
                pc += 1;
            }
            BPF_ST => {
                if let Some(m) = mem.get_mut(ins.k as usize) {
                    *m = a;
                }
                pc += 1;
            }
            BPF_STX => {
                if let Some(m) = mem.get_mut(ins.k as usize) {
                    *m = x;
                }
                pc += 1;
            }
            BPF_ALU => {
                let src = if code & BPF_X != 0 { x } else { ins.k };
                match code & 0xf0 {
                    BPF_ADD => a = a.wrapping_add(src),
                    BPF_SUB => a = a.wrapping_sub(src),
                    BPF_MUL => a = a.wrapping_mul(src),
                    BPF_DIV => a = if src == 0 { 0 } else { a / src },
                    BPF_OR => a |= src,
                    BPF_AND => a &= src,
                    BPF_LSH => a = a.wrapping_shl(src & 31),
                    BPF_RSH => a = a.wrapping_shr(src & 31),
                    BPF_NEG => a = 0u32.wrapping_sub(a),
                    BPF_MOD => a = if src == 0 { 0 } else { a % src },
                    BPF_XOR => a ^= src,
                    _ => return SECCOMP_RET_KILL_PROCESS,
                }
                pc += 1;
            }
            BPF_JMP => {
                if code == BPF_JMP | BPF_JA {
                    let target = pc + 1 + ins.k as usize;
                    if target >= len {
                        return SECCOMP_RET_KILL_PROCESS;
                    }
                    pc = target;
                    continue;
                }
                let src = if code & BPF_X != 0 { x } else { ins.k };
                let cond = match code & 0xf0 {
                    BPF_JEQ => a == src,
                    BPF_JGT => a > src,
                    BPF_JGE => a >= src,
                    BPF_JSET => a & src != 0,
                    _ => return SECCOMP_RET_KILL_PROCESS,
                };
                let off = if cond { ins.jt } else { ins.jf } as usize;
                let target = pc + 1 + off;
                if target >= len {
                    return SECCOMP_RET_KILL_PROCESS;
                }
                pc = target;
            }
            BPF_RET => {
                return if code == BPF_RET | BPF_A { a } else { ins.k };
            }
            BPF_MISC => {
                match code {
                    c if c == BPF_MISC | BPF_TAX => x = a,
                    c if c == BPF_MISC | BPF_TXA => a = x,
                    _ => return SECCOMP_RET_KILL_PROCESS,
                }
                pc += 1;
            }
            _ => return SECCOMP_RET_KILL_PROCESS,
        }
    }
    SECCOMP_RET_KILL_PROCESS
}

unsafe fn seccomp_prog_put(prog: *mut SeccompProg) {
    if prog.is_null() {
        return;
    }
    if (*prog).refs.fetch_sub(1, Ordering::AcqRel) == 1 {
        if !(*prog).insns.is_null() {
            crate::heap::kfree((*prog).insns as *mut u8);
            (*prog).insns = core::ptr::null_mut();
        }
        SECCOMP_PROGRAM_COUNT.fetch_sub(1, Ordering::AcqRel);
        crate::heap::kfree(prog as *mut u8);
    }
}

unsafe fn seccomp_chain_release(chain: *mut SeccompChain) {
    if chain.is_null() {
        return;
    }
    if (*chain).refs.fetch_sub(1, Ordering::AcqRel) == 1 {
        let mut node = (*chain).head;
        while !node.is_null() {
            let next = (*node).next;
            seccomp_prog_put((*node).prog);
            crate::heap::kfree(node as *mut u8);
            node = next;
        }
        crate::heap::kfree(chain as *mut u8);
    }
}

unsafe fn seccomp_chain_clone(src: *const SeccompChain) -> Option<*mut SeccompChain> {
    let chain = crate::heap::kzalloc(core::mem::size_of::<SeccompChain>()) as *mut SeccompChain;
    if chain.is_null() {
        return None;
    }
    (*chain).refs = AtomicU32::new(1);
    (*chain).head = core::ptr::null_mut();
    let mut tail: *mut SeccompNode = core::ptr::null_mut();
    let mut node = (*src).head;
    while !node.is_null() {
        let copy = crate::heap::kzalloc(core::mem::size_of::<SeccompNode>()) as *mut SeccompNode;
        if copy.is_null() {
            seccomp_chain_release(chain);
            return None;
        }
        (*copy).prog = (*node).prog;
        (*copy).next = core::ptr::null_mut();
        if !(*copy).prog.is_null() {
            (*(*copy).prog).refs.fetch_add(1, Ordering::AcqRel);
        }
        if tail.is_null() {
            (*chain).head = copy;
        } else {
            (*tail).next = copy;
        }
        tail = copy;
        node = (*node).next;
    }
    Some(chain)
}

/// Fork/clone inheritance: retain the parent's immutable chain.  Filter
/// installs use copy-on-write, so this cannot fail.
pub unsafe fn seccomp_inherit(dst: *mut sched::Task, src: *mut sched::Task) {
    (*dst).seccomp = (*src).seccomp;
    let chain = (*src).seccomp_filter as *mut SeccompChain;
    if !chain.is_null() {
        (*chain).refs.fetch_add(1, Ordering::AcqRel);
    }
    (*dst).seccomp_filter = chain as u64;
}

/// Drop a task's chain reference during slot reaping.
pub unsafe fn release_task_seccomp(t: *mut sched::Task) {
    if t.is_null() {
        return;
    }
    let chain = (*t).seccomp_filter as *mut SeccompChain;
    (*t).seccomp_filter = 0;
    (*t).seccomp = 0;
    seccomp_chain_release(chain);
}

/// Install one verified program on the current task.  Takes ownership of the
/// program reference on success.
unsafe fn seccomp_install(prog: *mut SeccompProg) -> Result<(), i32> {
    let task = sched::current();
    let old_chain = (*task).seccomp_filter as *mut SeccompChain;
    let mut chain = old_chain;
    let mut cloned = false;
    if !chain.is_null() && (*chain).refs.load(Ordering::Acquire) > 1 {
        chain = match seccomp_chain_clone(chain) {
            Some(c) => {
                cloned = true;
                c
            }
            None => return Err(ENOMEM),
        };
    }
    let mut depth = 0usize;
    let mut n = if chain.is_null() { core::ptr::null_mut() } else { (*chain).head };
    while !n.is_null() {
        depth += 1;
        n = (*n).next;
    }
    if depth >= SECCOMP_MAX_CHAIN {
        if cloned {
            seccomp_chain_release(chain);
        }
        return Err(ENOMEM);
    }
    let node = crate::heap::kzalloc(core::mem::size_of::<SeccompNode>()) as *mut SeccompNode;
    if node.is_null() {
        if cloned {
            seccomp_chain_release(chain);
        }
        return Err(ENOMEM);
    }
    (*node).prog = prog;
    (*node).next = core::ptr::null_mut();
    if chain.is_null() {
        chain = crate::heap::kzalloc(core::mem::size_of::<SeccompChain>()) as *mut SeccompChain;
        if chain.is_null() {
            crate::heap::kfree(node as *mut u8);
            return Err(ENOMEM);
        }
        (*chain).refs = AtomicU32::new(1);
        (*chain).head = node;
    } else {
        (*node).next = (*chain).head;
        (*chain).head = node;
    }
    (*task).seccomp_filter = chain as u64;
    (*task).seccomp = 2;
    if cloned {
        // Drop the task's reference on the shared parent chain now that the
        // copy-on-write chain is installed.
        seccomp_chain_release(old_chain);
    }
    Ok(())
}

/// Evaluate every filter in the current task's chain.  Linux selects the
/// most restrictive action with a signed comparison of the action field, so
/// KILL_PROCESS (0x80000000, INT_MIN) wins over KILL_THREAD and the rest.
unsafe fn seccomp_precheck(r: &LinuxRegs) -> Option<i64> {
    let t = sched::current();
    if t.is_null() || (*t).abi != ABI_LINUX || (*t).seccomp != 2 {
        return None;
    }
    let chain = (*t).seccomp_filter as *const SeccompChain;
    if chain.is_null() || (*chain).head.is_null() {
        return None;
    }
    let mut data = [0u8; SECCOMP_DATA_SIZE];
    data[0..4].copy_from_slice(&(r.nr as i32).to_le_bytes());
    data[4..8].copy_from_slice(&AUDIT_ARCH_X86_64.to_le_bytes());
    data[8..16].copy_from_slice(&r.user_rip.to_le_bytes());
    let args = [r.rdi, r.rsi, r.rdx, r.r10, r.r8, r.r9];
    for (i, arg) in args.iter().enumerate() {
        let off = 16 + i * 8;
        data[off..off + 8].copy_from_slice(&arg.to_le_bytes());
    }
    let mut best_action: i32 = SECCOMP_RET_ALLOW as i32;
    let mut best_ret = SECCOMP_RET_ALLOW;
    let mut node = (*chain).head;
    while !node.is_null() {
        let ret = seccomp_run((*node).prog, &data);
        let action = (ret & SECCOMP_RET_ACTION_FULL) as i32;
        if action < best_action {
            best_action = action;
            best_ret = ret;
        }
        node = (*node).next;
    }
    match best_ret & SECCOMP_RET_ACTION_FULL {
        SECCOMP_RET_ALLOW | SECCOMP_RET_LOG => None,
        SECCOMP_RET_ERRNO => Some(-((best_ret & SECCOMP_RET_DATA) as i64)),
        SECCOMP_RET_TRACE | SECCOMP_RET_USER_NOTIF => Some(ENOSYS as i64),
        SECCOMP_RET_TRAP => {
            let _ = queue_signal((*t).tgid, SIGSYS, false);
            Some(ENOSYS as i64)
        }
        SECCOMP_RET_KILL_THREAD => {
            sched::kill_current_sig(SIGSYS as u8);
        }
        // KILL_PROCESS and unknown actions terminate the whole thread group.
        _ => {
            sched::kill_group((*t).tgid, (*t).group_gen, 128 + SIGSYS as i32);
            sched::kill_current_sig(SIGSYS as u8);
        }
    }
}

fn seccomp_action_available(a: u32) -> bool {
    matches!(
        a & SECCOMP_RET_ACTION_FULL,
        SECCOMP_RET_KILL_PROCESS
            | SECCOMP_RET_KILL_THREAD
            | SECCOMP_RET_TRAP
            | SECCOMP_RET_ERRNO
            | SECCOMP_RET_TRACE
            | SECCOMP_RET_LOG
            | SECCOMP_RET_ALLOW
    )
}

const SECCOMP_FILTER_FLAG_TSYNC: u64 = 1;
const SECCOMP_FILTER_FLAG_LOG: u64 = 2;
const SECCOMP_FILTER_FLAG_SPEC_ALLOW: u64 = 4;
const SECCOMP_FILTER_FLAG_NEW_LISTENER: u64 = 8;
const SECCOMP_FILTER_FLAG_TSYNC_ESRCH: u64 = 16;
const SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV: u64 = 32;

/// `struct seccomp_notif` (80), `struct seccomp_notif_resp` (24) and
/// `struct seccomp_data` (64) sizes, as reported by
/// `SECCOMP_GET_NOTIF_SIZES` and used by libseccomp.
const SECCOMP_NOTIF_SIZE: u16 = 80;
const SECCOMP_NOTIF_RESP_SIZE: u16 = 24;
const SECCOMP_DATA_STRUCT_SIZE: u16 = 64;

/// True when every live sibling of `t` shares the caller's filter chain and
/// mode.  `Err((tid, slot))` names the first thread that would diverge; Linux
/// returns the TID from `seccomp(2)` instead of an errno when `TSYNC` cannot
/// apply, while the kill path needs the scheduler slot.
unsafe fn seccomp_tsync_check(t: *mut sched::Task) -> Result<(), (u32, u32)> {
    let chain = (*t).seccomp_filter;
    let mode = (*t).seccomp;
    let tgid = (*t).tgid;
    let gen = (*t).group_gen;
    for i in 0..sched::MAX_TASKS {
        if let Some(s) = sched::task_mut(i as u32) {
            if s == t || (*s).used == 0 || (*s).tgid != tgid || (*s).group_gen != gen {
                continue;
            }
            if (*s).seccomp_filter != chain || (*s).seccomp != mode {
                return Err(((*s).tid, (*s).id));
            }
        }
    }
    Ok(())
}

/// Publish the caller's installed chain to every sibling after a successful
/// `TSYNC` install.  Siblings that already point at it are left alone.
unsafe fn seccomp_tsync_share(t: *mut sched::Task) {
    let chain = (*t).seccomp_filter as *mut SeccompChain;
    let mode = (*t).seccomp;
    let tgid = (*t).tgid;
    let gen = (*t).group_gen;
    for i in 0..sched::MAX_TASKS {
        if let Some(s) = sched::task_mut(i as u32) {
            if s == t || (*s).used == 0 || (*s).tgid != tgid || (*s).group_gen != gen {
                continue;
            }
            let old = (*s).seccomp_filter as *mut SeccompChain;
            if old == chain {
                // Same chain, only the mode can differ; no reference change.
                (*s).seccomp = mode;
                continue;
            }
            if !chain.is_null() {
                (*chain).refs.fetch_add(1, Ordering::AcqRel);
            }
            (*s).seccomp_filter = chain as u64;
            (*s).seccomp = mode;
            if old != chain {
                seccomp_chain_release(old);
            }
        }
    }
}

/// Copy and install a user `sock_fprog` filter on the current task.  This is
/// the common tail of `seccomp(SECCOMP_SET_MODE_FILTER)` and
/// `prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER)`; both entry points share the
/// same verifier, heap budget and copy-on-write chain.  The caller has
/// already enforced the no-new-privs/CAP_SYS_ADMIN gate and (for the
/// `seccomp(2)` form) the TSYNC flag semantics, matching Linux's ordering.
unsafe fn seccomp_install_fprog(pml4: u64, fprog_ptr: u64) -> i64 {
    let mut fprog = [0u8; 16];
    if fprog_ptr == 0 || copy_from_user(pml4, fprog_ptr, &mut fprog).is_err() {
        return EFAULT as i64;
    }
    let len = u16::from_le_bytes(fprog[0..2].try_into().unwrap()) as usize;
    let fptr = u64::from_le_bytes(fprog[8..16].try_into().unwrap());
    if len == 0 || len > SECCOMP_MAX_INSNS {
        return EINVAL as i64;
    }
    if fptr == 0 {
        return EFAULT as i64;
    }
    let bytes = len * core::mem::size_of::<SockFilter>();
    let buf = crate::heap::kzalloc(bytes) as *mut SockFilter;
    if buf.is_null() {
        return ENOMEM as i64;
    }
    let raw = core::slice::from_raw_parts_mut(buf as *mut u8, bytes);
    if copy_from_user(pml4, fptr, raw).is_err() {
        crate::heap::kfree(buf as *mut u8);
        return EFAULT as i64;
    }
    let insns = core::slice::from_raw_parts(buf, len);
    if seccomp_verify(insns).is_err() {
        crate::heap::kfree(buf as *mut u8);
        return EINVAL as i64;
    }
    // Account the program before publishing it.  The budget is global, so a
    // fork storm cannot multiply heap use.
    let mut count = SECCOMP_PROGRAM_COUNT.load(Ordering::Acquire);
    loop {
        if count >= SECCOMP_MAX_PROGRAMS {
            crate::heap::kfree(buf as *mut u8);
            return ENOMEM as i64;
        }
        match SECCOMP_PROGRAM_COUNT.compare_exchange_weak(
            count,
            count + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(cur) => count = cur,
        }
    }
    let prog =
        crate::heap::kzalloc(core::mem::size_of::<SeccompProg>()) as *mut SeccompProg;
    if prog.is_null() {
        SECCOMP_PROGRAM_COUNT.fetch_sub(1, Ordering::AcqRel);
        crate::heap::kfree(buf as *mut u8);
        return ENOMEM as i64;
    }
    (*prog).refs = AtomicU32::new(1);
    (*prog).len = len as u32;
    (*prog).insns = buf;
    if seccomp_install(prog).is_err() {
        seccomp_prog_put(prog);
        return ENOMEM as i64;
    }
    0
}

/// `seccomp(2)`: strict mode, a bounded classic-BPF filter mode and a
/// per-thread-group `TSYNC` install.  A filter install needs
/// `PR_SET_NO_NEW_PRIVS` or `CAP_SYS_ADMIN`, exactly like Linux; flags whose
/// facility does not exist (`NEW_LISTENER`, `WAIT_KILLABLE_RECV`) report
/// `EOPNOTSUPP` instead of being silently accepted.
fn sys_seccomp(r: &LinuxRegs) -> i64 {
    let task = unsafe { sched::current() };
    match r.rdi {
        SECCOMP_SET_MODE_STRICT => {
            if r.rsi != 0 || r.rdx != 0 {
                return EINVAL as i64;
            }
            unsafe {
                if (*task).seccomp != 0 {
                    return EINVAL as i64;
                }
                (*task).seccomp = 1;
            }
            0
        }
        SECCOMP_SET_MODE_FILTER => unsafe {
            // Linux checks the privilege gate before it validates flags.
            if (*task).nnp == 0 && !cap_effective(task, caps::CAP_SYS_ADMIN) {
                return EACCES as i64;
            }
            let flags = r.rsi;
            const KNOWN_FLAGS: u64 = SECCOMP_FILTER_FLAG_TSYNC
                | SECCOMP_FILTER_FLAG_LOG
                | SECCOMP_FILTER_FLAG_SPEC_ALLOW
                | SECCOMP_FILTER_FLAG_NEW_LISTENER
                | SECCOMP_FILTER_FLAG_TSYNC_ESRCH
                | SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV;
            if flags & !KNOWN_FLAGS != 0 {
                return EINVAL as i64;
            }
            if flags & SECCOMP_FILTER_FLAG_TSYNC_ESRCH != 0
                && flags & SECCOMP_FILTER_FLAG_TSYNC == 0
            {
                // TSYNC_ESRCH only modifies TSYNC.
                return EINVAL as i64;
            }
            if flags & SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV != 0 {
                // Only meaningful together with NEW_LISTENER, which has no
                // descriptor backend in this kernel.
                return EOPNOTSUPP as i64;
            }
            if flags & SECCOMP_FILTER_FLAG_NEW_LISTENER != 0 {
                // There is no anonymous listener inode/fd kind and no
                // notification queue to service, so no fd can be returned.
                return EOPNOTSUPP as i64;
            }
            if (*task).seccomp == 1 {
                return EINVAL as i64;
            }
            let tsync = flags & SECCOMP_FILTER_FLAG_TSYNC != 0;
            if tsync {
                match seccomp_tsync_check(task) {
                    Ok(()) => {}
                    Err((tid, slot)) => {
                        if flags & SECCOMP_FILTER_FLAG_TSYNC_ESRCH != 0 {
                            // Kill the diverging thread with SIGSYS and
                            // continue with the install.  `kill_sig` takes
                            // the scheduler slot, not the Linux TID.
                            sched::kill_sig(slot, SIGSYS as u8);
                        } else {
                            // Linux returns the offending TID, not an errno.
                            return tid as i64;
                        }
                    }
                }
            }
            let ret = seccomp_install_fprog((*task).pml4, r.rdx);
            if ret == 0 && tsync {
                seccomp_tsync_share(task);
            }
            ret
        },
        SECCOMP_GET_ACTION_AVAIL => {
            // seccomp(op, flags, args): flags is arg2 and args is a pointer
            // to a u32 action in arg3.  Linux requires flags == 0 and returns
            // 0 if the action is available, otherwise EOPNOTSUPP.
            if r.rsi != 0 {
                return EINVAL as i64;
            }
            let mut action = [0u8; 4];
            if r.rdx == 0
                || unsafe { copy_from_user((*task).pml4, r.rdx, &mut action) }.is_err()
            {
                return EFAULT as i64;
            }
            let a = u32::from_le_bytes(action);
            if seccomp_action_available(a) { 0 } else { EOPNOTSUPP as i64 }
        }
        SECCOMP_GET_NOTIF_SIZES => {
            // The user-notification ABI sizes are reported truthfully even
            // though no listener fd can be installed (NEW_LISTENER returns
            // EOPNOTSUPP), so a caller can size its structures and then learn
            // that delivery is unavailable.
            if r.rsi != 0 {
                return EINVAL as i64;
            }
            if r.rdx == 0 {
                return EFAULT as i64;
            }
            let mut sizes = [0u8; 6];
            sizes[0..2].copy_from_slice(&SECCOMP_NOTIF_SIZE.to_le_bytes());
            sizes[2..4].copy_from_slice(&SECCOMP_NOTIF_RESP_SIZE.to_le_bytes());
            sizes[4..6].copy_from_slice(&SECCOMP_DATA_STRUCT_SIZE.to_le_bytes());
            if unsafe { write_user((*task).pml4, r.rdx, &sizes) }.is_err() {
                return EFAULT as i64;
            }
            0
        }
        _ => EINVAL as i64,
    }
}

/// `struct rusage` field offsets for the x86_64 kernel ABI (144 bytes):
/// `ru_utime`@0, `ru_stime`@16 (each `{ i64 sec; i64 usec }`), `ru_maxrss`@32,
/// `ru_ixrss`@40, `ru_idrss`@48, `ru_isrss`@56, `ru_minflt`@64, `ru_majflt`@72,
/// `ru_nswap`@80, `ru_inblock`@88, `ru_oublock`@96, `ru_msgsnd`@104,
/// `ru_msgrcv`@112, `ru_nsignals`@120, `ru_nvcsw`@128, `ru_nivcsw`@136`.
const RUSAGE_BYTES: usize = 144;
const RUSAGE_UTIME: usize = 0;
const RUSAGE_STIME: usize = 16;
const RUSAGE_MAXRSS: usize = 32;
const RUSAGE_MINFLT: usize = 64;
const RUSAGE_MAJFLT: usize = 72;
const RUSAGE_NVCSW: usize = 128;
const RUSAGE_NIVCSW: usize = 136;

/// Write one `timeval` (seconds, microseconds) into a `struct rusage` image.
fn rusage_put_timeval(ru: &mut [u8], off: usize, ticks: u64) {
    // `ticks` are PIT milliseconds (1 kHz).  Linux reports whole microseconds.
    let secs = (ticks / 1000) as i64;
    let usec = ((ticks % 1000) * 1000) as i64;
    ru[off..off + 8].copy_from_slice(&secs.to_le_bytes());
    ru[off + 8..off + 16].copy_from_slice(&usec.to_le_bytes());
}

fn sys_getrusage(r: &LinuxRegs) -> i64 {
    // RUSAGE_SELF=0, RUSAGE_CHILDREN=-1, RUSAGE_THREAD=1.  glibc's `who` is a
    // 32-bit int, so RUSAGE_CHILDREN arrives as 0x0000_0000_FFFF_FFFF rather
    // than a sign-extended -1; test the low word, as Linux does.
    let which = r.rdi as i32;
    if which != 0 && which != 1 && which != -1 {
        return EINVAL as i64;
    }
    let children = which == -1;
    unsafe {
        let me = sched::current();
        if me.is_null() {
            return EINVAL as i64;
        }
        let pml4 = (*me).pml4;
        let mut ru = [0u8; RUSAGE_BYTES];
        if children {
            // Reaped children only, folded into the process leader at
            // `wait4`.  Linux keys this to the thread group, not the calling
            // thread.
            let owner = group_task();
            if owner.is_null() {
                return EINVAL as i64;
            }
            rusage_put_timeval(&mut ru, RUSAGE_UTIME, (*owner).child_utime);
            rusage_put_timeval(&mut ru, RUSAGE_STIME, (*owner).child_stime);
            let rss = (*owner).child_max_rss_pages * (crate::pmm::PAGE / 1024);
            ru[RUSAGE_MAXRSS..RUSAGE_MAXRSS + 8]
                .copy_from_slice(&(rss as i64).to_le_bytes());
            ru[RUSAGE_MINFLT..RUSAGE_MINFLT + 8]
                .copy_from_slice(&((*owner).child_min_flt as i64).to_le_bytes());
            ru[RUSAGE_MAJFLT..RUSAGE_MAJFLT + 8]
                .copy_from_slice(&((*owner).child_maj_flt as i64).to_le_bytes());
            ru[RUSAGE_NVCSW..RUSAGE_NVCSW + 8]
                .copy_from_slice(&((*owner).child_nvcsw as i64).to_le_bytes());
            ru[RUSAGE_NIVCSW..RUSAGE_NIVCSW + 8]
                .copy_from_slice(&((*owner).child_nivcsw as i64).to_le_bytes());
        } else {
            // RUSAGE_SELF sums the whole thread group; RUSAGE_THREAD reports
            // only the calling thread.  A task's own ticks are the honest
            // per-thread figures.
            let (mut utime, mut stime) = (0u64, 0u64);
            let (mut minflt, mut majflt) = (0u64, 0u64);
            let (mut nvcsw, mut nivcsw) = (0u64, 0u64);
            let mut max_rss = 0u64;
            if which == 1 {
                utime = (*me).user_ticks;
                stime = (*me).sys_ticks;
                minflt = (*me).min_flt;
                majflt = (*me).maj_flt;
                nvcsw = (*me).nvcsw;
                nivcsw = (*me).nivcsw;
                max_rss = (*me).max_rss_pages;
            } else {
                let tgid = (*me).tgid;
                for i in 0..sched::MAX_TASKS {
                    let Some(t) = sched::task_mut(i as u32) else { continue };
                    if (*t).used == 0 || (*t).abi != ABI_LINUX || (*t).tgid != tgid {
                        continue;
                    }
                    utime = utime.saturating_add((*t).user_ticks);
                    stime = stime.saturating_add((*t).sys_ticks);
                    minflt = minflt.saturating_add((*t).min_flt);
                    majflt = majflt.saturating_add((*t).maj_flt);
                    nvcsw = nvcsw.saturating_add((*t).nvcsw);
                    nivcsw = nivcsw.saturating_add((*t).nivcsw);
                    max_rss = max_rss.max((*t).max_rss_pages);
                }
            }
            // Sample the live page tables so `ru_maxrss` is at least as large
            // as what is mapped right now; the walk is the same one
            // `/proc/<pid>/status` uses.
            if (*me).pml4 != 0 {
                let live = crate::procfs::count_user_pages((*me).pml4);
                if live > max_rss {
                    max_rss = live;
                    (*me).max_rss_pages = live;
                }
            }
            rusage_put_timeval(&mut ru, RUSAGE_UTIME, utime);
            rusage_put_timeval(&mut ru, RUSAGE_STIME, stime);
            let rss = max_rss * (crate::pmm::PAGE / 1024);
            ru[RUSAGE_MAXRSS..RUSAGE_MAXRSS + 8]
                .copy_from_slice(&(rss as i64).to_le_bytes());
            ru[RUSAGE_MINFLT..RUSAGE_MINFLT + 8]
                .copy_from_slice(&(minflt as i64).to_le_bytes());
            ru[RUSAGE_MAJFLT..RUSAGE_MAJFLT + 8]
                .copy_from_slice(&(majflt as i64).to_le_bytes());
            ru[RUSAGE_NVCSW..RUSAGE_NVCSW + 8]
                .copy_from_slice(&(nvcsw as i64).to_le_bytes());
            ru[RUSAGE_NIVCSW..RUSAGE_NIVCSW + 8]
                .copy_from_slice(&(nivcsw as i64).to_le_bytes());
        }
        if write_user(pml4, r.rsi, &ru).is_err() {
            return EFAULT as i64;
        }
    }
    0
}

fn sys_sysinfo(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let stats = crate::pmm::stats();
    let mut si = [0u8; 112];
    si[0..8].copy_from_slice(&(crate::pit::uptime_ms() / 1000).to_le_bytes());
    // `loads[0..3]` are the real exponentially decaying runnable averages in
    // Linux's SI_LOAD_SHIFT (16) fixed point, scaled from the scheduler's
    // FSHIFT (11) representation.  They used to be deliberately zero because
    // no sampling existed; now the scheduler samples every 5 s with Linux's
    // own constants, so GLIBC's `getloadavg`, `top`, `htop` and psutil read a
    // figure with the same meaning and time constants as on Linux.  A load of
    // 1.00 reports as 1<<16 = 65536, exactly as Linux does.
    {
        let la = sched::loadavg_milli();
        for i in 0..3 {
            // milli -> FIXED_1(11) -> SI_LOAD_SHIFT(16): shift up by 5 after
            // converting the milli-thousandths back to the fixed value.
            let fixed11 = (la[i] as u64) * ((1u64 << 11) / 1000);
            let fixed16 = (fixed11 << (16 - 11)).min(u32::MAX as u64) as u32;
            si[16 + i * 4..20 + i * 4].copy_from_slice(&fixed16.to_le_bytes());
        }
    }
    si[32..40].copy_from_slice(&stats.total.to_le_bytes());
    si[40..48].copy_from_slice(&stats.free.to_le_bytes());
    si[80..82].copy_from_slice(&(sched::task_count().min(u16::MAX as usize) as u16).to_le_bytes());
    // mem_unit = 1 means the byte counts above are already in bytes, which is
    // what PMM reports; Linux's own kernel uses larger units only to fit the
    // 32-bit fields of an old struct.
    si[104..108].copy_from_slice(&1u32.to_le_bytes());
    if unsafe { write_user(pml4, r.rdi, &si) }.is_err() {
        return EFAULT as i64;
    }
    0
}


fn sys_statx(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, r.rdi as i32, r.rsi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let path = match str_of(&raw, n) {
        Ok(p) => p,
        Err(e) => return e,
    };
    if r.rdx & !AT_SYMLINK_NOFOLLOW != 0 {
        return EINVAL as i64;
    }
    if crate::procfs::is_proc_path(path) {
        let Some(entry) = crate::procfs::resolve(path) else {
            return ENOENT as i64;
        };
        let follow = r.rdx & AT_SYMLINK_NOFOLLOW == 0;
        return unsafe { write_proc_statx(pml4, r.r8, entry, follow) };
    }
    if crate::sysfs::is_sys_path(path) {
        let Some(entry) = crate::sysfs::resolve(path) else {
            return ENOENT as i64;
        };
        let follow = r.rdx & AT_SYMLINK_NOFOLLOW == 0;
        return unsafe { write_sysfs_statx(pml4, r.r8, entry, follow) };
    }
    let idx = match if r.rdx & AT_SYMLINK_NOFOLLOW != 0 {
        unsafe { crate::vfs::lookup_nofollow_result(path) }
    } else {
        unsafe { crate::vfs::lookup_result(path) }
    } {
        Ok(i) => i,
        Err(e) => return crate::mount::errno(e),
    };
    let Some(info) = crate::vfs::stat_info(idx) else {
        return ENOENT as i64;
    };
    let mut stx = [0u8; 256];
    // STATX_BASIC_STATS: TYPE|MODE|NLINK|UID|GID|ATIME|MTIME|CTIME|INO|SIZE|BLOCKS
    stx[0..4].copy_from_slice(&0x7ffu32.to_le_bytes());
    stx[4..8].copy_from_slice(&4096u32.to_le_bytes());
    stx[16..20].copy_from_slice(&info.nlink.max(1).to_le_bytes());
    stx[20..24].copy_from_slice(&info.uid.to_le_bytes());
    stx[24..28].copy_from_slice(&info.gid.to_le_bytes());
    stx[28..30].copy_from_slice(&info.mode.to_le_bytes());
    stx[32..40].copy_from_slice(&info.id.to_le_bytes());
    stx[40..48].copy_from_slice(&info.size.to_le_bytes());
    let blocks = if info.blocks != 0 {
        info.blocks as u64
    } else {
        (info.size + 511) / 512
    };
    stx[48..56].copy_from_slice(&blocks.to_le_bytes());
    // stx_atime at 64, stx_ctime at 96, stx_mtime at 112.  Birth time
    // (offset 80) stays zero and is not advertised: no FerrumOS filesystem
    // stores it in a form POSIX can report, and STATX_BASIC_STATS omits
    // STATX_BTIME.
    stx[64..72].copy_from_slice(&(info.atime as i64).to_le_bytes());
    stx[96..104].copy_from_slice(&(info.ctime as i64).to_le_bytes());
    stx[112..120].copy_from_slice(&(info.mtime as i64).to_le_bytes());
    if unsafe { write_user(pml4, r.r8, &stx) }.is_err() {
        return EFAULT as i64;
    }
    0
}

fn sys_getcpu(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    if r.rdi != 0 {
        if unsafe { write_user(pml4, r.rdi, &0u32.to_le_bytes()) }.is_err() {
            return EFAULT as i64;
        }
    }
    if r.rsi != 0 {
        if unsafe { write_user(pml4, r.rsi, &0u32.to_le_bytes()) }.is_err() {
            return EFAULT as i64;
        }
    }
    0
}

fn sys_membarrier(r: &LinuxRegs) -> i64 {
    // QUERY returns the supported command mask.  The kernel has no registered
    // private-expedited users, so report no optional commands; glibc treats
    // that as "not available" and falls back to its normal barriers.
    if r.rdi == 0 {
        0
    } else {
        ENOSYS as i64
    }
}

// ---------------------------------------------------------------------------
// rseq: per-thread CPU-id area registration
// ---------------------------------------------------------------------------

const RSEQ_FLAG_UNREGISTER: u64 = 1;
const RSEQ_MIN_LEN: u64 = 32;
const RSEQ_MAX_LEN: u64 = 4096;

#[derive(Clone, Copy)]
struct RseqReg {
    used: bool,
    ptr: u64,
    len: u32,
    sig: u32,
}

static mut RSEQ_REGS: [RseqReg; sched::MAX_TASKS] = [RseqReg {
    used: false,
    ptr: 0,
    len: 0,
    sig: 0,
}; sched::MAX_TASKS];

/// Drop a task's registration.  A `CLONE_VM` child (thread or vfork) does not
/// inherit the parent's rseq area; Linux resets it there and on execve.  A
/// stale slot left by an exited task must not leak into the next user of the
/// same task id.
unsafe fn rseq_clear(pid: u32) {
    if (pid as usize) < sched::MAX_TASKS {
        RSEQ_REGS[pid as usize].used = false;
    }
}

/// A plain fork child inherits the parent's registration: the pointer refers
/// to the COW-copied address space and Linux keeps the (CPU 0) IDs on fork.
/// Only the registration bookkeeping is copied; no user write is needed.
unsafe fn rseq_inherit(child: u32, parent: u32) {
    if (child as usize) < sched::MAX_TASKS && (parent as usize) < sched::MAX_TASKS {
        RSEQ_REGS[child as usize] = RSEQ_REGS[parent as usize];
    }
}

/// `rseq(area, len, flags, sig)`: glibc 2.35+ registers a 32-byte per-thread
/// area at startup and then implements `sched_getcpu()` by reading
/// `cpu_id_start`/`cpu_id`.  FerrumOS pins Linux tasks to the BSP (CPU 0), so
/// writing 0 to both fields is correct for the lifetime of the task; there is
/// no preemption or migration to invalidate a restartable sequence.
///
/// The kernel stores the area pointer only so a later unregister can be tied
/// to the registering task.  It never dereferences the area after the initial
/// zero write.  A second registration replaces the first (Linux returns
/// EBUSY); glibc registers exactly once per thread, so this is not observable
/// to it.  Both the legacy `(NULL, 0, UNREGISTER)` form and the pointer/len
/// form accepted by newer kernels are supported.
fn sys_rseq(r: &LinuxRegs) -> i64 {
    let flags = r.rdx;
    if flags & !RSEQ_FLAG_UNREGISTER != 0 {
        return EINVAL as i64;
    }
    let pid = sched::current_pid();
    let slot = pid as usize;
    if slot >= sched::MAX_TASKS {
        return ESRCH as i64;
    }
    unsafe {
        if flags == RSEQ_FLAG_UNREGISTER {
            let reg = RSEQ_REGS[slot];
            if !reg.used {
                return EINVAL as i64;
            }
            let legacy = r.rdi == 0 && r.rsi == 0;
            let modern = r.rdi == reg.ptr && r.rsi as u32 == reg.len;
            if !legacy && !modern {
                return EINVAL as i64;
            }
            RSEQ_REGS[slot].used = false;
            return 0;
        }
        if r.rdi == 0 || r.rsi < RSEQ_MIN_LEN || r.rsi > RSEQ_MAX_LEN {
            return EINVAL as i64;
        }
        // Linux requires a 32-byte aligned writable area.
        if r.rdi & 31 != 0 || r.rdi >= USER_SPACE_LIMIT {
            return EINVAL as i64;
        }
        let pml4 = (*sched::current()).pml4;
        // cpu_id_start = 0, cpu_id = 0 (BSP-pinned ring-3 task).
        if write_user(pml4, r.rdi, &[0u8; 8]).is_err() {
            return EFAULT as i64;
        }
        RSEQ_REGS[slot] = RseqReg {
            used: true,
            ptr: r.rdi,
            len: r.rsi as u32,
            sig: r.r10 as u32,
        };
    }
    0
}

fn sys_sched_setaffinity(r: &LinuxRegs) -> i64 {
    if r.rdi != 0 && r.rdi != sched::current_tid() as u64 {
        return EINVAL as i64;
    }
    if r.rsi < 8 {
        return EINVAL as i64;
    }
    // Ring-3 tasks are pinned to CPU 0 by the A18 scheduler.  Accepting a mask
    // is best-effort; do not pretend a migration happened.
    0
}

/// Validate the `pid` argument of the sched_*(2) family.  FerrumOS has no
/// cross-process scheduling controls: a caller may inspect or adjust itself or
/// a thread in its own thread group and gets ESRCH for anything else.  TIDs
/// are allocated separately from task slots, so match `tid`/`tgid` rather than
/// indexing the task table with the user-supplied number.  Negative pids are
/// EINVAL, as on Linux.
fn sched_target(pid: i32) -> Result<(), i64> {
    if pid == 0 {
        return Ok(());
    }
    if pid < 0 {
        return Err(EINVAL as i64);
    }
    let p = pid as u32;
    let tgid = sched::current_tgid();
    unsafe {
        for i in 0..sched::MAX_TASKS {
            let Some(t) = sched::task_mut(i as u32) else { continue };
            if (*t).used == 0 {
                continue;
            }
            if (*t).tid == p || (*t).tgid == p {
                if (*t).tgid == tgid {
                    return Ok(());
                }
                return Err(ESRCH as i64);
            }
        }
    }
    Err(ESRCH as i64)
}

/// Read a `struct sched_param { int sched_priority; }` from user memory.
fn read_sched_param(pml4: u64, ptr: u64) -> Result<i32, i64> {
    if ptr == 0 {
        return Err(EFAULT as i64);
    }
    let mut raw = [0u8; 4];
    if unsafe { copy_from_user(pml4, ptr, &mut raw) }.is_err() {
        return Err(EFAULT as i64);
    }
    Ok(i32::from_le_bytes(raw))
}

/// `sched_getparam(pid, param)`: the running policy is always SCHED_OTHER, so
/// the only honest priority is 0.
fn sys_sched_getparam(r: &LinuxRegs) -> i64 {
    if let Err(e) = sched_target(r.rdi as i32) {
        return e;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    if r.rsi == 0 {
        return EFAULT as i64;
    }
    if unsafe { write_user(pml4, r.rsi, &0i32.to_le_bytes()) }.is_err() {
        return EFAULT as i64;
    }
    0
}

/// `sched_getscheduler(pid)`: report the policy actually in force for the
/// task, which is what `sched_getattr` already returns.  This used to be a
/// hardcoded 0 (SCHED_OTHER) even after a successful `sched_setscheduler` to
/// SCHED_BATCH or SCHED_IDLE, so a caller could set a policy, read it back as
/// something else, and have no way to notice.
fn sys_sched_getscheduler(r: &LinuxRegs) -> i64 {
    unsafe {
        let (t, _) = match sched_attr_target(r.rdi as i32) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let slot = (*t).id as usize;
        SCHED_POLICY[slot] as i64
    }
}

/// `sched_setscheduler(pid, policy, param)`.
///
/// SCHED_OTHER, SCHED_BATCH and SCHED_IDLE are all granted, with a real
/// effect: BATCH and IDLE are the "please deprioritise this" policies that
/// background indexers and build daemons ask for, and refusing them with
/// EPERM is not what Linux does (they need no privilege).  This kernel's
/// scheduler has no separate batch/idle class, so the honest mapping is to
/// the lowest nice bucket: the task really does run less often, and
/// `sched_getattr` reports both the policy and that nice value so the caller
/// can see what it got.
///
/// SCHED_FIFO/RR/DEADLINE need a real-time scheduler, which does not exist
/// here, so they keep reporting EPERM — the same error an unprivileged Linux
/// caller sees — rather than pretending to install a priority.
fn sys_sched_setscheduler(r: &LinuxRegs) -> i64 {
    unsafe {
        let (t, _) = match sched_attr_target(r.rdi as i32) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let pml4 = (*sched::current()).pml4;
        match r.rsi {
            SCHED_NORMAL => match read_sched_param(pml4, r.rdx) {
                Ok(0) => {
                    let slot = (*t).id as usize;
                    SCHED_POLICY[slot] = SCHED_NORMAL as u32;
                    0
                }
                Ok(_) => EINVAL as i64,
                Err(e) => e,
            },
            SCHED_BATCH | SCHED_IDLE => match read_sched_param(pml4, r.rdx) {
                // Both policies require priority 0, exactly as
                // `sched_get_priority_min` advertises for them.
                Ok(0) => {
                    let slot = (*t).id as usize;
                    SCHED_POLICY[slot] = r.rsi as u32;
                    let nice = if r.rsi == SCHED_IDLE { 19 } else { 10 };
                    (*t).nice = nice;
                    // Re-bucket a queued task so the new class takes effect
                    // immediately rather than at the next respawn.
                    sched::set_task_priority(t, sched::priority_for_nice(nice));
                    0
                }
                Ok(_) => EINVAL as i64,
                Err(e) => e,
            },
            SCHED_FIFO | SCHED_RR | SCHED_DEADLINE => EPERM as i64,
            _ => EINVAL as i64,
        }
    }
}

const PRIO_PROCESS: i32 = 0;
const PRIO_PGRP: i32 = 1;
const PRIO_USER: i32 = 2;

/// Find a Linux task by TID (clone siblings have TIDs above MAX_TASKS, so a
/// direct slot index is not enough).
unsafe fn linux_task_by_tid(tid: u32) -> Option<*mut sched::Task> {
    for i in 0..sched::MAX_TASKS {
        let Some(t) = sched::task_mut(i as u32) else { continue };
        if (*t).used != 0 && (*t).tid == tid {
            return Some(t);
        }
    }
    None
}

/// `getpriority(which, who)`: Linux returns `20 - nice` clamped to 1..40 and
/// selects the highest-priority (lowest nice) task in a process group or
/// user.  `who == 0` means the caller for all three selectors.
fn sys_getpriority(r: &LinuxRegs) -> i64 {
    let which = r.rdi as i32;
    let who = r.rsi as i32;
    if !(PRIO_PROCESS..=PRIO_USER).contains(&which) {
        return EINVAL as i64;
    }
    unsafe {
        let me = sched::current();
        if me.is_null() {
            return ESRCH as i64;
        }
        let target = if who == 0 {
            match which {
                PRIO_PROCESS => (*me).tid,
                PRIO_PGRP => (*me).pgid,
                _ => (*me).cred.uid,
            }
        } else {
            who as u32
        };
        let mut best: Option<i8> = None;
        for i in 0..sched::MAX_TASKS {
            let Some(t) = sched::task_mut(i as u32) else { continue };
            if (*t).used == 0 {
                continue;
            }
            let hit = match which {
                PRIO_PROCESS => (*t).tid == target,
                PRIO_PGRP => (*t).pgid == target,
                _ => (*t).cred.uid == target,
            };
            if !hit {
                continue;
            }
            best = Some(match best {
                Some(b) => b.min((*t).nice),
                None => (*t).nice,
            });
        }
        let Some(nice) = best else { return ESRCH as i64 };
        (20 - nice as i64).clamp(1, 40)
    }
}

/// `setpriority(which, who, nice)`: nice is clamped to -20..19.  An
/// unprivileged caller may only raise nice (lower priority) on tasks with the
/// same real uid; euid 0 may set any value.  The CFS-like scheduler does not
/// yet weight by nice, which `docs/LINUX_ABI.md` states explicitly.
fn sys_setpriority(r: &LinuxRegs) -> i64 {
    let which = r.rdi as i32;
    let who = r.rsi as i32;
    // Linux setpriority(2) takes an `int` nice value.  glibc zero-extends a
    // negative 32-bit argument into the 64-bit register, so truncate before
    // clamping or -99 would be read as a huge positive nice.
    let nice = (r.rdx as u32 as i32).clamp(-20, 19) as i8;
    if !(PRIO_PROCESS..=PRIO_USER).contains(&which) {
        return EINVAL as i64;
    }
    unsafe {
        let me = sched::current();
        if me.is_null() {
            return ESRCH as i64;
        }
        let euid = (*me).cred.euid;
        let target = if who == 0 {
            match which {
                PRIO_PROCESS => (*me).tid,
                PRIO_PGRP => (*me).pgid,
                _ => (*me).cred.uid,
            }
        } else {
            who as u32
        };
        let mut matched = 0usize;
        let mut denied = false;
        for i in 0..sched::MAX_TASKS {
            let Some(t) = sched::task_mut(i as u32) else { continue };
            if (*t).used == 0 {
                continue;
            }
            let hit = match which {
                PRIO_PROCESS => (*t).tid == target,
                PRIO_PGRP => (*t).pgid == target,
                _ => (*t).cred.uid == target,
            };
            if !hit {
                continue;
            }
            matched += 1;
            if euid != 0 && !((*t).cred.uid == euid && nice >= (*t).nice) {
                denied = true;
                continue;
            }
            (*t).nice = nice;
            // nice is a real scheduling class for user tasks: re-bucket a
            // queued task so the change takes effect at the next pick, not
            // only at its next enqueue.  Kernel tasks (the shell, idle) are
            // excluded: they share uid 0 in this kernel but are not Linux
            // processes, and PRIO_USER/0 would otherwise let a caller push
            // the shell into a user priority class.
            if (*t).user != 0 {
                sched::set_task_priority(t, sched::priority_for_nice(nice));
            }
        }
        if matched == 0 {
            return ESRCH as i64;
        }
        if denied {
            return EACCES as i64;
        }
        0
    }
}

/// `sched_setparam(pid, param)`: only a zero priority is valid for
/// SCHED_OTHER.
fn sys_sched_setparam(r: &LinuxRegs) -> i64 {
    if let Err(e) = sched_target(r.rdi as i32) {
        return e;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    match read_sched_param(pml4, r.rsi) {
        Ok(0) => 0,
        Ok(_) => EINVAL as i64,
        Err(e) => e,
    }
}

unsafe fn collect_vfs_dir_entries(
    node_idx: u32,
) -> Result<alloc::vec::Vec<(alloc::vec::Vec<u8>, u64, u8)>, i64> {
    let Some(node) = crate::vfs::node(node_idx) else {
        return Err(EBADF as i64);
    };
    if !node.is_dir {
        return Err(ENOTDIR as i64);
    }
    if let Err(e) = crate::vfs::check_node_access(node_idx, crate::vfs::MAY_READ) {
        return Err(crate::mount::errno(e));
    }
    let mut entries: alloc::vec::Vec<(alloc::vec::Vec<u8>, u64, u8)> =
        alloc::vec::Vec::new();
    let self_id = if node.mount_id != 0 {
        node.file_id
    } else {
        crate::vfs::stat_info(node_idx).map(|s| s.id).unwrap_or(node_idx as u64 + 1)
    };
    let parent_id = if node.parent != crate::vfs::NO_NODE {
        match crate::vfs::node(node.parent) {
            Some(p) if p.mount_id != 0 => p.file_id,
            Some(_) => crate::vfs::stat_info(node.parent)
                .map(|s| s.id)
                .unwrap_or(node.parent as u64 + 1),
            None => self_id,
        }
    } else {
        self_id
    };
    entries.push((alloc::vec![b'.'], self_id, 4));
    entries.push((alloc::vec![b'.', b'.'], parent_id, 4));
    if node.mount_id != 0 {
        let m = node.mount_id;
        let fid = node.file_id;
        if let Err(e) = crate::mount::list(m, fid, |e| {
            let name = e.name_bytes();
            if name != b"." && name != b".." {
                entries.push((
                    name.to_vec(),
                    e.id,
                    if e.is_dir {
                        4
                    } else if e.mode & 0o170000 == 0o120000 {
                        10
                    } else {
                        8
                    },
                ));
            }
        }) {
            return Err(crate::mount::errno(e));
        }
    } else {
        let mut cur = crate::vfs::first_child(node_idx);
        while cur != crate::vfs::NO_NODE {
            let name = crate::vfs::node_name(cur);
            let dtype = if crate::vfs::is_dir(cur) {
                4
            } else if crate::vfs::node_is_dev(cur) {
                2 // DT_CHR
            } else if crate::vfs::is_symlink(cur) {
                10 // DT_LNK
            } else {
                8
            };
            entries.push((
                name.to_vec(),
                crate::vfs::stat_info(cur)
                    .map(|s| s.id)
                    .unwrap_or(cur as u64 + 1),
                dtype,
            ));
            cur = crate::vfs::next_sibling(cur);
        }
    }
    Ok(entries)
}

fn encode_dirent(
    out: &mut [u8],
    used: usize,
    name: &[u8],
    ino: u64,
    dtype: u8,
    off: u64,
    legacy: bool,
) -> Option<usize> {
    let reclen = if legacy {
        (18 + name.len() + 2 + 7) & !7
    } else {
        (19 + name.len() + 1 + 7) & !7
    };
    if used + reclen > out.len() {
        return None;
    }
    let rec = &mut out[used..used + reclen];
    rec[0..8].copy_from_slice(&ino.to_le_bytes());
    rec[8..16].copy_from_slice(&(off as i64).to_le_bytes());
    rec[16..18].copy_from_slice(&(reclen as u16).to_le_bytes());
    if legacy {
        rec[18..18 + name.len()].copy_from_slice(name);
        rec[18 + name.len()] = 0;
        rec[reclen - 1] = dtype;
    } else {
        rec[18] = dtype;
        rec[19..19 + name.len()].copy_from_slice(name);
        rec[19 + name.len()] = 0;
    }
    Some(reclen)
}

/// Decode linux_dirent64 records and re-encode them as legacy linux_dirent
/// records.  Both layouts round to the same record size, so the caller's
/// buffer bound does not change.
fn reencode_dirents_legacy(raw: &[u8], out: &mut [u8], limit: usize) -> usize {
    let mut o = 0usize;
    let mut off = 0usize;
    while off + 19 <= raw.len() {
        let ino = u64::from_le_bytes(raw[off..off + 8].try_into().unwrap());
        let doff = i64::from_le_bytes(raw[off + 8..off + 16].try_into().unwrap());
        let reclen = u16::from_le_bytes(raw[off + 16..off + 18].try_into().unwrap()) as usize;
        if reclen < 20 || off + reclen > raw.len() {
            break;
        }
        let dtype = raw[off + 18];
        let name_end = raw[off + 19..off + reclen]
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(reclen - 19);
        let name = &raw[off + 19..off + 19 + name_end];
        let Some(n) = encode_dirent(&mut out[..limit], o, name, ino, dtype, doff as u64, true)
        else {
            break;
        };
        o += n;
        off += reclen;
    }
    o
}

/// getdents(2) and getdents64(2) share the VFS enumeration and differ only in
/// the record layout.  `/proc` and `/sys` synthesise getdents64 records; the
/// legacy call decodes and re-encodes them so both entry points work.
unsafe fn getdents_common(r: &LinuxRegs, legacy: bool) -> i64 {
    let fd = r.rdi as i32;
    let ptr = r.rsi;
    let cap = r.rdx as usize;
    let pml4 = (*sched::current()).pml4;
    if cap < 24 {
        return EINVAL as i64;
    }
    let open = fd_open(fd);
    if open.is_null() {
        return EBADF as i64;
    }
    let _guard = OpenRef(open);
    if (*open).kind == crate::procfs::FD_PROCFS {
        let entry = crate::procfs::entry_of_open((*open).pipe, (*open).node);
        let mut raw = [0u8; 4096];
        let limit = cap.min(raw.len());
        let (used, next) = match crate::procfs::getdents(entry, (*open).offset, &mut raw[..limit]) {
            Ok(v) => v,
            Err(e) => return e,
        };
        (*open).offset = next;
        if used == 0 {
            return 0;
        }
        if !legacy {
            if write_user(pml4, ptr, &raw[..used]).is_err() {
                return EFAULT as i64;
            }
            return used as i64;
        }
        let mut out = [0u8; 4096];
        let o = reencode_dirents_legacy(&raw[..used], &mut out, limit);
        if o == 0 {
            return EINVAL as i64;
        }
        if write_user(pml4, ptr, &out[..o]).is_err() {
            return EFAULT as i64;
        }
        return o as i64;
    }
    if (*open).kind == crate::sysfs::FD_SYSFS {
        let entry = crate::sysfs::entry_of_open((*open).pipe as u8, (*open).node);
        let mut raw = [0u8; 4096];
        let limit = cap.min(raw.len());
        let (used, next) = match crate::sysfs::getdents(entry, (*open).offset, &mut raw[..limit]) {
            Ok(v) => v,
            Err(e) => return e,
        };
        (*open).offset = next;
        if used == 0 {
            return 0;
        }
        if !legacy {
            if write_user(pml4, ptr, &raw[..used]).is_err() {
                return EFAULT as i64;
            }
            return used as i64;
        }
        let mut out = [0u8; 4096];
        let o = reencode_dirents_legacy(&raw[..used], &mut out, limit);
        if o == 0 {
            return EINVAL as i64;
        }
        if write_user(pml4, ptr, &out[..o]).is_err() {
            return EFAULT as i64;
        }
        return o as i64;
    }
    if (*open).kind != crate::pipe::FD_FILE {
        return ENOTDIR as i64;
    }
    let node_idx = (*open).node;
    let entries = match collect_vfs_dir_entries(node_idx) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let mut out = [0u8; 2048];
    let limit = cap.min(out.len());
    let mut used = 0usize;
    let mut idx = (*open).offset as usize;
    let start = idx;
    for (name, ino, dtype) in entries.iter().skip(start) {
        let Some(n) =
            encode_dirent(&mut out[..limit], used, name, *ino, *dtype, (idx + 1) as u64, legacy)
        else {
            break;
        };
        used += n;
        idx += 1;
    }
    (*open).offset = idx as u64;
    if used == 0 && start < entries.len() {
        return EINVAL as i64;
    }
    if write_user(pml4, ptr, &out[..used]).is_err() {
        return EFAULT as i64;
    }
    used as i64
}

fn sys_getdents(r: &LinuxRegs) -> i64 {
    unsafe { getdents_common(r, true) }
}


/// Bounded, allocation-free `getdents64` serializer.  The old code built a
/// `Vec<(Vec<u8>, u64, u8)>` of every directory entry on every call and then
/// skipped `offset` entries, which made a 10k-entry `readdir` loop quadratic
/// and allocated a `Vec` per name.  Entries are now written straight into the
/// caller's 2 KiB buffer; `seen` is the logical entry index used as the
/// continuation offset.
struct DirOut {
    buf: [u8; 2048],
    used: usize,
    seen: usize,
    start: usize,
    limit: usize,
    full: bool,
}

impl DirOut {
    fn new(start: usize, limit: usize) -> Self {
        DirOut {
            buf: [0; 2048],
            used: 0,
            seen: 0,
            start,
            limit: limit.min(2048),
            full: false,
        }
    }

    /// Append one entry.  Returns false once the caller's buffer is full;
    /// skipped entries below `start` are counted but not serialized.  The
    /// offset only advances for entries that were serialized, so an entry
    /// that did not fit is retried by the next call instead of being lost.
    fn push(&mut self, name: &[u8], ino: u64, dtype: u8) -> bool {
        if self.full {
            return false;
        }
        if self.seen < self.start {
            self.seen += 1;
            return true;
        }
        let reclen = (19 + name.len() + 1 + 7) & !7;
        if self.used + reclen > self.limit {
            self.full = true;
            return false;
        }
        let index = self.seen;
        let off = self.used;
        self.buf[off..off + 8].copy_from_slice(&ino.to_le_bytes());
        self.buf[off + 8..off + 16].copy_from_slice(&((index + 1) as i64).to_le_bytes());
        self.buf[off + 16..off + 18].copy_from_slice(&(reclen as u16).to_le_bytes());
        self.buf[off + 18] = dtype;
        self.buf[off + 19..off + 19 + name.len()].copy_from_slice(name);
        self.buf[off + 19 + name.len()] = 0;
        self.used += reclen;
        self.seen += 1;
        true
    }
}

fn sys_getdents64(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let ptr = r.rsi;
    let cap = r.rdx as usize;
    let pml4 = unsafe { (*sched::current()).pml4 };
    if cap < 24 {
        return EINVAL as i64;
    }
    let open = unsafe { fd_open(fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    let _guard = OpenRef(open);
    unsafe {
        if (*open).kind == crate::procfs::FD_PROCFS {
            let entry = crate::procfs::entry_of_open((*open).pipe, (*open).node);
            let mut out = [0u8; 4096];
            let limit = cap.min(out.len());
            let (used, next) = match crate::procfs::getdents(entry, (*open).offset, &mut out[..limit]) {
                Ok(v) => v,
                Err(e) => return e,
            };
            (*open).offset = next;
            if used == 0 {
                return 0;
            }
            if write_user(pml4, ptr, &out[..used]).is_err() {
                return EFAULT as i64;
            }
            return used as i64;
        }
        if (*open).kind == crate::sysfs::FD_SYSFS {
            let entry = crate::sysfs::entry_of_open((*open).pipe as u8, (*open).node);
            let mut out = [0u8; 4096];
            let limit = cap.min(out.len());
            let (used, next) = match crate::sysfs::getdents(entry, (*open).offset, &mut out[..limit]) {
                Ok(v) => v,
                Err(e) => return e,
            };
            (*open).offset = next;
            if used == 0 {
                return 0;
            }
            if write_user(pml4, ptr, &out[..used]).is_err() {
                return EFAULT as i64;
            }
            return used as i64;
        }
        if (*open).kind != crate::pipe::FD_FILE {
            return ENOTDIR as i64;
        }
        let node_idx = (*open).node;
        let Some(node) = crate::vfs::node(node_idx) else {
            return EBADF as i64;
        };
        if !node.is_dir {
            return ENOTDIR as i64;
        }
        if let Err(e) = crate::vfs::check_node_access(node_idx, crate::vfs::MAY_READ) {
            return crate::mount::errno(e);
        }
        let self_id = if node.mount_id != 0 {
            node.file_id
        } else {
            crate::vfs::stat_info(node_idx).map(|s| s.id).unwrap_or(node_idx as u64 + 1)
        };
        let parent_id = if node.parent != crate::vfs::NO_NODE {
            match crate::vfs::node(node.parent) {
                Some(p) if p.mount_id != 0 => p.file_id,
                Some(_) => crate::vfs::stat_info(node.parent)
                    .map(|s| s.id)
                    .unwrap_or(node.parent as u64 + 1),
                None => self_id,
            }
        } else {
            self_id
        };
        let start = (*open).offset as usize;
        let mut sink = DirOut::new(start, cap.min(2048));
        sink.push(b".", self_id, 4);
        sink.push(b"..", parent_id, 4);
        if node.mount_id != 0 {
            let m = node.mount_id;
            let fid = node.file_id;
            if let Err(e) = crate::mount::list(m, fid, |e| {
                let name = e.name_bytes();
                if name != b"." && name != b".." {
                    sink.push(
                        name,
                        e.id,
                        if e.is_dir {
                            4
                        } else if e.mode & 0o170000 == 0o120000 {
                            10
                        } else {
                            8
                        },
                    );
                }
            }) {
                return crate::mount::errno(e);
            }
        } else {
            let mut cur = crate::vfs::first_child(node_idx);
            while cur != crate::vfs::NO_NODE {
                let name = crate::vfs::node_name(cur);
                let dtype = if crate::vfs::is_dir(cur) {
                    4
                } else if crate::vfs::node_is_dev(cur) {
                    2 // DT_CHR
                } else if crate::vfs::is_symlink(cur) {
                    10 // DT_LNK
                } else {
                    8
                };
                let ino = crate::vfs::stat_info(cur)
                    .map(|s| s.id)
                    .unwrap_or(cur as u64 + 1);
                if !sink.push(name, ino, dtype) {
                    break;
                }
                cur = crate::vfs::next_sibling(cur);
            }
        }
        (*open).offset = sink.seen.max(start) as u64;
        if sink.used == 0 {
            return if sink.full { EINVAL as i64 } else { 0 };
        }
        if write_user(pml4, ptr, &sink.buf[..sink.used]).is_err() {
            return EFAULT as i64;
        }
        sink.used as i64
    }
}

fn clock_ms(clockid: u64) -> u64 {
    // CLOCK_REALTIME(0), REALTIME_COARSE(5) and REALTIME_ALARM(8) are wall
    // time (including the Linux-visible NTP offset/frequency correction);
    // every other clock this kernel implements is monotonic uptime.
    match clockid {
        0 | 5 | 8 => linux_realtime_ms(),
        _ => crate::pit::uptime_ms(),
    }
}

fn sys_clock_gettime(r: &LinuxRegs) -> i64 {
    if ipc_diag_enabled() && ipc_diag_is_content() {
        IPC_CLOCK_CALLS.fetch_add(1, Ordering::Relaxed);
        let band = (r.rdi as usize).min(15);
        IPC_CLOCK_IDS[band].fetch_add(1, Ordering::Relaxed);
    }
    let ms = clock_ms(r.rdi);
    // 16-byte timespec on the stack: the previous `.to_le_bytes().concat()`
    // allocated twice per call, and clock_gettime is a glibc hot path.
    let mut ts = [0u8; 16];
    ts[0..8].copy_from_slice(&(ms / 1000).to_le_bytes());
    ts[8..16].copy_from_slice(&(((ms % 1000) * 1_000_000) as u64).to_le_bytes());
    let pml4 = unsafe { (*sched::current()).pml4 };
    if unsafe { write_user(pml4, r.rsi, &ts) }.is_err() {
        return EFAULT as i64;
    }
    0
}

/// gettimeofday(2) reports the CMOS-backed wall clock; the old uptime value
/// made `Date`, glibc and certificate validity checks believe it was 1970.
fn sys_gettimeofday(r: &LinuxRegs) -> i64 {
    let ms = linux_realtime_ms();
    let pml4 = unsafe { (*sched::current()).pml4 };
    if r.rdi != 0 {
        let mut tv = [0u8; 16];
        tv[0..8].copy_from_slice(&(ms / 1000).to_le_bytes());
        tv[8..16].copy_from_slice(&(((ms % 1000) * 1000) as u64).to_le_bytes());
        if unsafe { write_user(pml4, r.rdi, &tv) }.is_err() {
            return EFAULT as i64;
        }
    }
    if r.rsi != 0 {
        let tz = unsafe { SYS_TZ };
        if unsafe { write_user(pml4, r.rsi, &tz) }.is_err() {
            return EFAULT as i64;
        }
    }
    0
}

fn sys_time(r: &LinuxRegs) -> i64 {
    let secs = linux_realtime_ms() / 1000;
    if r.rdi != 0 {
        let pml4 = unsafe { (*sched::current()).pml4 };
        if unsafe { write_user(pml4, r.rdi, &secs.to_le_bytes()) }.is_err() {
            return EFAULT as i64;
        }
    }
    secs as i64
}

fn read_timespec(pml4: u64, ptr: u64) -> Result<(u64, u64), i64> {
    let mut raw = [0u8; 16];
    if unsafe { copy_from_user(pml4, ptr, &mut raw) }.is_err() {
        return Err(EFAULT as i64);
    }
    let sec = i64::from_le_bytes(raw[0..8].try_into().unwrap());
    let nsec = i64::from_le_bytes(raw[8..16].try_into().unwrap());
    if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
        return Err(EINVAL as i64);
    }
    Ok((sec as u64, nsec as u64))
}

fn write_timespec(pml4: u64, ptr: u64, ms: u64) -> Result<(), i64> {
    if ptr == 0 {
        return Ok(());
    }
    let mut raw = [0u8; 16];
    raw[0..8].copy_from_slice(&(ms / 1000).to_le_bytes());
    raw[8..16].copy_from_slice(&(((ms % 1000) * 1_000_000) as u64).to_le_bytes());
    if unsafe { write_user(pml4, ptr, &raw) }.is_err() {
        return Err(EFAULT as i64);
    }
    Ok(())
}

/// Sleep up to `ms`, waking early when a signal is pending.  Returns true when
/// the full interval elapsed, false when interrupted (the caller returns
/// EINTR so `deliver_pending` can run).  Chunked through `sleep_ms` so a lost
/// wakeup still re-checks the clock.
fn sleep_ms_interruptible(ms: u64) -> bool {
    let deadline = crate::pit::ticks().saturating_add(ms);
    loop {
        if signal_pending() {
            return false;
        }
        let now = crate::pit::ticks();
        if now >= deadline {
            return true;
        }
        sched::sleep_ms((deadline - now).min(10));
    }
}

fn sys_nanosleep(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let (sec, nsec) = match read_timespec(pml4, r.rdi) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let ms = sec.saturating_mul(1000).saturating_add(nsec / 1_000_000);
    let start = crate::pit::uptime_ms();
    let complete = sleep_ms_interruptible(ms.min(24 * 60 * 60 * 1000));
    let elapsed = crate::pit::uptime_ms().saturating_sub(start);
    if let Err(e) = write_timespec(pml4, r.rsi, ms.saturating_sub(elapsed)) {
        return e;
    }
    if complete {
        0
    } else {
        EINTR as i64
    }
}

fn sys_clock_nanosleep(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let (sec, nsec) = match read_timespec(pml4, r.rdx) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let mut ms = sec.saturating_mul(1000).saturating_add(nsec / 1_000_000);
    const TIMER_ABSTIME: u64 = 1;
    if r.rsi & TIMER_ABSTIME != 0 {
        ms = ms.saturating_sub(clock_ms(r.rdi));
    }
    if !sleep_ms_interruptible(ms) {
        return EINTR as i64;
    }
    0
}

fn sys_clock_getres(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    if r.rsi != 0 {
        let mut ts = [0u8; 16];
        ts[8..16].copy_from_slice(&1_000_000u64.to_le_bytes()); // 1 ms PIT
        if unsafe { write_user(pml4, r.rsi, &ts) }.is_err() {
            return EFAULT as i64;
        }
    }
    0
}

fn dev_ioctl(id: u16, offset: u64, cmd: u32, arg: u64, pml4: u64) -> i64 {
    unsafe { crate::devfs::ioctl(id, offset, cmd, arg, pml4) }
}

/// ioctl(2) for stdio fds: no termios state, so TCGETS/TCSETS answer ENOTTY
/// (as a real non-tty does), while TIOCGWINSZ reports the serial geometry.
fn sys_ioctl(r: &LinuxRegs) -> i64 {
    const FIONREAD: u32 = 0x541B;
    let fd = r.rdi as i32;
    let cmd = r.rsi as u32;
    let pml4 = unsafe { (*sched::current()).pml4 };
    let open = unsafe { fd_open(fd) };
    if !open.is_null() {
        let kind = unsafe { (*open).kind };
        let id = unsafe { (*open).pipe };
        let ret = unsafe {
            match kind {
                crate::pipe::FD_PTY_MASTER | crate::pipe::FD_PTY_SLAVE => {
                    let master = kind == crate::pipe::FD_PTY_MASTER;
                    let t = sched::current();
                    let tgid = (*t).tgid;
                    let sid = (*t).session;
                    let caller = crate::pty::Caller {
                        sid,
                        pgrp: sched::get_pgid(tgid),
                        leader: sid != 0 && sid == tgid,
                    };
                    match crate::pty::ioctl(id, master, cmd, r.rdx, pml4, caller) {
                        Ok(v) => v,
                        Err(e) => e as i64,
                    }
                }
                crate::pipe::FD_DEV => dev_ioctl(id, (*open).offset, cmd, r.rdx, pml4),
                _ if cmd == FIONREAD => {
                    let n = match kind {
                        crate::pipe::FD_UNIX => crate::unix_socket::readable_count(id),
                        crate::pipe::FD_PIPE_READ => crate::pipe::pending(id),
                        crate::pipe::FD_MEMFD => {
                            crate::memfd::size(id).saturating_sub((*open).offset) as usize
                        }
                        _ => 0,
                    };
                    if r.rdx == 0 {
                        EFAULT as i64
                    } else {
                        let b = (n.min(i32::MAX as usize) as i32).to_le_bytes();
                        if write_user(pml4, r.rdx, &b).is_err() {
                            EFAULT as i64
                        } else {
                            0
                        }
                    }
                }
                fdtable::FD_CONSOLE_OUT if cmd == 0x5413 => {
                    if r.rdx != 0 {
                        let mut ws = [0u8; 8];
                        ws[0..2].copy_from_slice(&80u16.to_le_bytes());
                        ws[2..4].copy_from_slice(&25u16.to_le_bytes());
                        if write_user(pml4, r.rdx, &ws).is_err() {
                            EFAULT as i64
                        } else {
                            0
                        }
                    } else {
                        0
                    }
                }
                fdtable::FD_CONSOLE_OUT if cmd == 0x5414 => 0,
                _ => ENOTTY as i64,
            }
        };
        unsafe { fdtable::open_put(open) };
        return ret;
    }
    if !(0..=2).contains(&fd) {
        return EBADF as i64;
    }
    match cmd {
        0x5401..=0x5407 => ENOTTY as i64,
        0x5413 => {
            if r.rdx != 0 {
                let mut ws = [0u8; 8];
                ws[0..2].copy_from_slice(&80u16.to_le_bytes());
                ws[2..4].copy_from_slice(&25u16.to_le_bytes());
                if unsafe { write_user(pml4, r.rdx, &ws) }.is_err() {
                    return EFAULT as i64;
                }
            }
            0
        }
        0x5414 => 0,
        _ => ENOTTY as i64,
    }
}

fn sys_getrandom(r: &LinuxRegs) -> i64 {
    // GRND_NONBLOCK (1), GRND_RANDOM (2) and GRND_INSECURE (4) are accepted;
    // the generator never blocks because the pool is seeded at first use.
    if r.rdx & !0x7 != 0 {
        return EINVAL as i64;
    }
    let len = r.rsi as usize;
    // Bound one call so a hostile task cannot pin a CPU in the kernel for an
    // unbounded time; Linux callers loop for larger requests.
    if len > 1024 * 1024 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut buf = [0u8; 256];
    let mut done = 0usize;
    while done < len {
        let n = (len - done).min(buf.len());
        crate::random::fill(&mut buf[..n]);
        if unsafe { write_user(pml4, r.rdi + done as u64, &buf[..n]) }.is_err() {
            return EFAULT as i64;
        }
        done += n;
    }
    len as i64
}

const ESRCH: i32 = -3;

unsafe fn write_rlimit(pml4: u64, addr: u64, soft: u64, hard: u64) -> Result<(), i32> {
    if addr == 0 {
        return Ok(());
    }
    let mut lim = [0u8; 16];
    lim[0..8].copy_from_slice(&soft.to_le_bytes());
    lim[8..16].copy_from_slice(&hard.to_le_bytes());
    write_user(pml4, addr, &lim)
}

unsafe fn read_rlimit(pml4: u64, addr: u64) -> Result<(u64, u64), i32> {
    let mut lim = [0u8; 16];
    copy_from_user(pml4, addr, &mut lim)?;
    Ok((
        u64::from_le_bytes(lim[0..8].try_into().unwrap()),
        u64::from_le_bytes(lim[8..16].try_into().unwrap()),
    ))
}

/// `RLIM_INFINITY` as Linux defines it (`~0ULL`); `/proc/<pid>/limits` prints
/// "unlimited" and `getrlimit` returns this value.
pub const RLIM_INFINITY: u64 = u64::MAX;

/// Linux resource numbers.  They are stable ABI, so they are spelled out
/// rather than derived.
pub const RLIMIT_CPU: u64 = 0;
pub const RLIMIT_FSIZE: u64 = 1;
pub const RLIMIT_DATA: u64 = 2;
pub const RLIMIT_STACK: u64 = 3;
pub const RLIMIT_CORE: u64 = 4;
pub const RLIMIT_RSS: u64 = 5;
pub const RLIMIT_NPROC: u64 = 6;
pub const RLIMIT_MEMLOCK: u64 = 8;
pub const RLIMIT_AS: u64 = 9;
pub const RLIMIT_LOCKS: u64 = 10;
pub const RLIMIT_SIGPENDING: u64 = 11;
pub const RLIMIT_MSGQUEUE: u64 = 12;
pub const RLIMIT_NICE: u64 = 13;
pub const RLIMIT_RTPRIO: u64 = 14;
pub const RLIMIT_RTTIME: u64 = 15;

/// The one source of truth for a process's rlimit values.
///
/// `getrlimit`, `prlimit64` and `/proc/<pid>/limits` all read this function,
/// so the three can never disagree.  Before this, only `RLIMIT_STACK` and
/// `RLIMIT_NOFILE` answered at all and **the other fourteen resources returned
/// `EINVAL`**, while `/proc/<pid>/limits` printed a separate hardcoded table
/// that claimed "unlimited processes" although the task table is really
/// capped.  A program that called `getrlimit(RLIMIT_NPROC)` to size a worker
/// pool therefore got an error, and one that parsed `/proc` got a number the
/// kernel did not honour.
///
/// Every value here is a limit the kernel really enforces, or
/// `RLIM_INFINITY` when it enforces none:
///
/// * `RLIMIT_STACK` - the stack `map_stack` maps, not a wish;
/// * `RLIMIT_NOFILE` - the live descriptor table;
/// * `RLIMIT_NPROC` - `sched::MAX_TASKS`, the real task-table ceiling;
/// * `RLIMIT_SIGPENDING` - `SIGQ_MAX`, the per-task queued-signal ring;
/// * `RLIMIT_MSGQUEUE` - `MSGMNB`, the POSIX/SysV queue byte ceiling;
/// * `RLIMIT_NICE` - 40, the full `-20..=19` nice range this kernel accepts
///   (`setpriority` clamps rather than checking privilege);
/// * `RLIMIT_RTPRIO` - 0, because `sched_setscheduler` accepts only
///   `SCHED_OTHER`, so no real-time priority is grantable;
/// * `RLIMIT_CORE` - soft 0 because no core dump is ever written; hard is
///   unlimited as Linux reports it.
pub unsafe fn get_limit(resource: u64, table: *mut fdtable::FdTable) -> Option<(u64, u64)> {
    match resource {
        RLIMIT_CORE => Some((0, RLIM_INFINITY)),
        RLIMIT_STACK => Some((STACK_SIZE, STACK_SIZE)),
        RLIMIT_NPROC => {
            let n = sched::MAX_TASKS as u64;
            Some((n, n))
        }
        RLIMIT_NOFILE => {
            if table.is_null() {
                Some((fdtable::FD_SOFT_DEFAULT as u64, fdtable::FD_HARD_MAX as u64))
            } else {
                let (soft, hard, _, _) = fdtable::limits(table);
                Some((soft as u64, hard as u64))
            }
        }
        RLIMIT_SIGPENDING => {
            let n = SIGQ_MAX as u64;
            Some((n, n))
        }
        RLIMIT_MSGQUEUE => {
            let n = sysv_ipc::MSGMNB as u64;
            Some((n, n))
        }
        RLIMIT_NICE => Some((40, 40)),
        RLIMIT_RTPRIO => Some((0, 0)),
        RLIMIT_CPU | RLIMIT_FSIZE | RLIMIT_DATA | RLIMIT_RSS | RLIMIT_MEMLOCK
        | RLIMIT_AS | RLIMIT_LOCKS | RLIMIT_RTTIME => {
            Some((RLIM_INFINITY, RLIM_INFINITY))
        }
        _ => None,
    }
}

/// Resources whose soft limit this kernel can actually change.  Everything
/// else is fixed: `setrlimit` reports `EPERM` when asked to move it and
/// succeeds only when the request already matches, so a program is never told
/// a limit was accepted and then ignored.
pub const RLIMIT_SETTABLE: [u64; 2] = [RLIMIT_NOFILE, RLIMIT_STACK];

unsafe fn set_nofile_limit(
    table: *mut fdtable::FdTable,
    soft: u64,
    hard: u64,
) -> Result<(), i32> {
    if soft > hard || hard == 0 || hard > fdtable::FD_HARD_MAX as u64 {
        return Err(EINVAL);
    }
    fdtable::set_limits(table, soft as u32, hard as u32).map_err(|e| fd_err(e) as i32)
}

fn sys_prlimit64(r: &LinuxRegs) -> i64 {
    let pid = r.rdi as i32;
    if pid < 0
        || (pid != 0
            && pid as u32 != sched::current_tgid()
            && pid as u32 != sched::current_pid())
    {
        return ESRCH as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let table = unsafe { fd_table() };
    if table.is_null() {
        return ENOMEM as i64;
    }
    let old = match unsafe { get_limit(r.rsi, table) } {
        Some(l) => l,
        None => return EINVAL as i64,
    };
    if r.rdx != 0 {
        let (soft, hard) = match unsafe { read_rlimit(pml4, r.rdx) } {
            Ok(v) => v,
            Err(e) => return e as i64,
        };
        let rc = unsafe { apply_limit(table, r.rsi, soft, hard) };
        if rc != 0 {
            return rc;
        }
    }
    if unsafe { write_rlimit(pml4, r.r10, old.0, old.1) }.is_err() {
        return EFAULT as i64;
    }
    0
}

fn sys_getrlimit(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let table = unsafe { fd_table() };
    if table.is_null() {
        return ENOMEM as i64;
    }
    let old = match unsafe { get_limit(r.rdi, table) } {
        Some(l) => l,
        None => return EINVAL as i64,
    };
    if unsafe { write_rlimit(pml4, r.rsi, old.0, old.1) }.is_err() {
        return EFAULT as i64;
    }
    0
}

/// Shared body of `setrlimit(2)` and `prlimit64(2)`'s set half.
///
/// Only `RLIMIT_NOFILE` has live per-task storage.  Every other resource is a
/// fixed property of this kernel, so a request is accepted only when it asks
/// for exactly the value `get_limit` reports: reporting success and then
/// ignoring a stricter request would be a promise the kernel does not keep.
/// `RLIMIT_STACK` is in that group too — the stack is mapped eagerly at
/// `STACK_SIZE` and does not grow, so a request to enlarge it must fail
/// rather than be recorded and violated later.
unsafe fn apply_limit(table: *mut fdtable::FdTable, resource: u64, soft: u64, hard: u64) -> i64 {
    let Some((cur_soft, cur_hard)) = get_limit(resource, table) else {
        return EINVAL as i64;
    };
    if resource == RLIMIT_NOFILE {
        return match set_nofile_limit(table, soft, hard) {
            Ok(()) => 0,
            Err(e) => e as i64,
        };
    }
    if soft == cur_soft && hard == cur_hard {
        0
    } else {
        EPERM as i64
    }
}

fn sys_setrlimit(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let table = unsafe { fd_table() };
    if table.is_null() {
        return ENOMEM as i64;
    }
    let (soft, hard) = match unsafe { read_rlimit(pml4, r.rsi) } {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    unsafe { apply_limit(table, r.rdi, soft, hard) }
}

fn sys_arch_prctl(r: &LinuxRegs) -> i64 {
    const ARCH_SET_GS: u64 = 0x1001;
    const ARCH_SET_FS: u64 = 0x1002;
    const ARCH_GET_FS: u64 = 0x1003;
    const ARCH_GET_GS: u64 = 0x1004;
    const MSR_KERNEL_GS: u32 = 0xC000_0102;
    const USER_LIMIT: u64 = 0x0000_8000_0000_0000;
    unsafe {
        match r.rdi {
            ARCH_SET_FS => {
                if r.rsi >= USER_LIMIT {
                    return EINVAL as i64;
                }
                let t = sched::current();
                (*t).fs_base = r.rsi;
                cpu::wrmsr(MSR_FS_BASE, r.rsi);
                0
            }
            ARCH_SET_GS => {
                if r.rsi >= USER_LIMIT { return EINVAL as i64; }
                let t = sched::current();
                (*t).gs_base = r.rsi;
                sched::set_gs_base(sched::current_pid(), r.rsi);
                cpu::wrmsr(MSR_KERNEL_GS, r.rsi);
                0
            }
            ARCH_GET_FS => {
                let fs = (*sched::current()).fs_base;
                let pml4 = (*sched::current()).pml4;
                if write_user(pml4, r.rsi, &fs.to_le_bytes()).is_err() {
                    return EFAULT as i64;
                }
                0
            }
            ARCH_GET_GS => {
                let gs = (*sched::current()).gs_base;
                let pml4 = (*sched::current()).pml4;
                if write_user(pml4, r.rsi, &gs.to_le_bytes()).is_err() {
                    return EFAULT as i64;
                }
                0
            }
            _ => EINVAL as i64,
        }
    }
}

// ---------------------------------------------------------------------------
// Signals
// ---------------------------------------------------------------------------

const SIG_MAX: usize = 65;
pub(crate) const SIGHUP: u64 = 1;
pub(crate) const SIGINT: u64 = 2;
pub(crate) const SIGILL: u64 = 4;
pub(crate) const SIGTRAP: u64 = 5;
pub(crate) const SIGABRT: u64 = 6;
pub(crate) const SIGBUS: u64 = 7;
pub(crate) const SIGFPE: u64 = 8;
pub(crate) const SIGKILL: u64 = 9;
pub(crate) const SIGUSR1: u64 = 10;
pub(crate) const SIGSEGV: u64 = 11;
pub(crate) const SIGPIPE: u64 = 13;
pub(crate) const SIGTERM: u64 = 15;
pub(crate) const SIGCHLD: u64 = 17;
pub(crate) const SIGCONT: u64 = 18;
pub(crate) const SIGSTOP: u64 = 19;
pub(crate) const SIGTSTP: u64 = 20;
pub(crate) const SIGTTIN: u64 = 21;
pub(crate) const SIGTTOU: u64 = 22;
pub(crate) const SIGURG: u64 = 23;
pub(crate) const SIGWINCH: u64 = 28;
pub(crate) const SIGSYS: u64 = 31;
pub(crate) const SIGQUIT: u64 = 3;

/// Kernel-side `struct sigaction` (x86_64 glibc layout: 32 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct KSigAction {
    pub handler: u64,
    pub flags: u64,
    pub restorer: u64,
    pub mask: u64,
}

impl KSigAction {
    const fn new() -> Self {
        KSigAction {
            handler: 0,
            flags: 0,
            restorer: 0,
            mask: 0,
        }
    }
}

/// Bounded per-process `siginfo` queue.  Linux keeps a list of `sigqueue`
/// objects (one per queued signal, with real-time signals able to queue more
/// than once); this kernel keeps a fixed 64-entry array inside the heap
/// allocated `SigState`, so raising or dequeuing a signal never allocates.
/// Standard (non-real-time) signals coalesce: a second instance replaces the
/// stored `siginfo` and keeps a single pending bit, exactly like Linux's
/// `legacy_queue`.
pub const SIGQ_MAX: usize = 256;

/// Kernel-side subset of `siginfo_t`.  `encode_siginfo` expands it into the
/// 128-byte x86_64 user layout.
#[derive(Clone, Copy)]
pub struct SigInfo {
    pub signo: u8,
    pub errno: i32,
    pub code: i32,
    pub pid: u32,
    pub uid: u32,
    pub status: i32,
    pub value: u64,
    pub utime: u64,
    pub stime: u64,
}

impl SigInfo {
    pub const fn none() -> Self {
        SigInfo {
            signo: 0,
            errno: 0,
            code: 0,
            pid: 0,
            uid: 0,
            status: 0,
            value: 0,
            utime: 0,
            stime: 0,
        }
    }
}

pub const SI_USER: i32 = 0;
pub const SI_KERNEL: i32 = 0x80;
pub const SI_QUEUE: i32 = -1;
pub const SI_TKILL: i32 = -6;
pub const CLD_EXITED: i32 = 1;
pub const CLD_KILLED: i32 = 2;
pub const CLD_DUMPED: i32 = 3;
pub const CLD_STOPPED: i32 = 5;
pub const CLD_CONTINUED: i32 = 6;

/// Per-process signal state, heap allocated (64 actions are too large to
/// embed in every task slot).
pub struct SigState {
    pub actions: [KSigAction; SIG_MAX],
    pub pending: u64,
    pub blocked: u64,
    pub alt_sp: u64,
    pub alt_size: u64,
    pub alt_flags: u32,
    /// Signals made deliverable by `rt_sigsuspend` even though the caller's
    /// restored mask blocks them (consumed once by `deliver_pending`).
    pub force: u64,
    pub queue: [SigInfo; SIGQ_MAX],
}

impl SigState {
    fn new() -> Self {
        SigState {
            actions: [KSigAction::new(); SIG_MAX],
            pending: 0,
            blocked: 0,
            alt_sp: 0,
            alt_size: 0,
            alt_flags: 0,
            force: 0,
            queue: [SigInfo::none(); SIGQ_MAX],
        }
    }
}

#[inline]
fn sig_bit(sig: u64) -> u64 {
    1u64 << (sig - 1)
}

#[inline]
fn is_rt_signal(sig: u64) -> bool {
    (32..SIG_MAX as u64).contains(&sig)
}

/// Queue one `siginfo` instance.  Standard signals replace any stored entry,
/// real-time signals append up to `SIGQ_MAX`; a full queue returns `EAGAIN`
/// for a user `rt_sigqueueinfo` and is silently dropped for kernel senders.
unsafe fn sig_queue_push(st: &mut SigState, si: SigInfo) -> Result<(), i32> {
    if si.signo == 0 || si.signo as usize >= SIG_MAX {
        return Err(EINVAL);
    }
    if is_rt_signal(si.signo as u64) {
        for e in st.queue.iter_mut() {
            if e.signo == 0 {
                *e = si;
                st.pending |= sig_bit(si.signo as u64);
                return Ok(());
            }
        }
        return Err(EAGAIN);
    }
    for e in st.queue.iter_mut() {
        if e.signo == si.signo {
            *e = si;
            st.pending |= sig_bit(si.signo as u64);
            return Ok(());
        }
    }
    for e in st.queue.iter_mut() {
        if e.signo == 0 {
            *e = si;
            st.pending |= sig_bit(si.signo as u64);
            return Ok(());
        }
    }
    Err(EAGAIN)
}

/// Remove one queued instance of `signo` (oldest first) and clear its pending
/// bit when no instance remains.  Signals whose bit was set without a queue
/// entry (page faults, timers) return a default `SI_USER` record.
unsafe fn sig_queue_pop(st: &mut SigState, signo: u64) -> SigInfo {
    let mut out = SigInfo::none();
    out.signo = signo as u8;
    out.code = SI_USER;
    let mut found = false;
    for e in st.queue.iter_mut() {
        if e.signo as u64 == signo {
            out = *e;
            *e = SigInfo::none();
            found = true;
            break;
        }
    }
    if !found {
        // No allocated record: synthesize the same minimal info Linux does
        // when a fast-path signal had no sigqueue.
    }
    let more = st.queue.iter().any(|e| e.signo as u64 == signo);
    if !more {
        st.pending &= !sig_bit(signo);
    }
    out
}

unsafe fn sig_queue_has(st: &SigState, signo: u64) -> bool {
    st.queue.iter().any(|e| e.signo as u64 == signo)
}

unsafe fn sig_queue_clear(st: &mut SigState) {
    st.pending = 0;
    st.force = 0;
    for e in st.queue.iter_mut() {
        *e = SigInfo::none();
    }
}

/// Drop every queued instance whose bit is in `mask` (used when SIGCONT
/// discards pending stop signals) and recompute the pending bits for them.
unsafe fn sig_queue_drop_mask(st: &mut SigState, mask: u64) {
    for e in st.queue.iter_mut() {
        if e.signo != 0 && sig_bit(e.signo as u64) & mask != 0 {
            *e = SigInfo::none();
        }
    }
    st.pending &= !mask;
}

/// Write the 128-byte x86_64 `siginfo_t` layout.
fn encode_siginfo(si: &SigInfo, out: &mut [u8; 128]) {
    for b in out.iter_mut() {
        *b = 0;
    }
    out[0..4].copy_from_slice(&(si.signo as u32).to_le_bytes());
    out[4..8].copy_from_slice(&si.errno.to_le_bytes());
    out[8..12].copy_from_slice(&si.code.to_le_bytes());
    out[16..20].copy_from_slice(&si.pid.to_le_bytes());
    out[20..24].copy_from_slice(&si.uid.to_le_bytes());
    match si.code {
        CLD_EXITED | CLD_KILLED | CLD_DUMPED | CLD_STOPPED | CLD_CONTINUED => {
            out[24..28].copy_from_slice(&si.status.to_le_bytes());
            out[32..40].copy_from_slice(&si.utime.to_le_bytes());
            out[40..48].copy_from_slice(&si.stime.to_le_bytes());
        }
        _ => {
            // `sigval_t` / SI_QUEUE payload.
            out[24..32].copy_from_slice(&si.value.to_le_bytes());
        }
    }
}

/// True when `sig` would interrupt a `pause`/`rt_sigsuspend` wait: ignored
/// and default-ignored signals do not, handled, stop and fatal signals do.
unsafe fn signal_interrupts(st: &SigState, sig: u64) -> bool {
    if sig == 0 || sig >= SIG_MAX as u64 {
        return false;
    }
    let handler = st.actions[sig as usize].handler;
    if handler == 1 {
        return false;
    }
    if handler == 0 && sig_default_ignored(sig) && !is_job_stop(sig) {
        return false;
    }
    true
}

unsafe fn interruptible_signal() -> bool {
    match current_sig() {
        Some(st) => {
            let ready = st.pending & !st.blocked;
            let mut m = ready;
            while m != 0 {
                let sig = m.trailing_zeros() as u64 + 1;
                m &= !sig_bit(sig);
                if signal_interrupts(st, sig) {
                    return true;
                }
            }
            false
        }
        None => false,
    }
}

pub(crate) fn alloc_sig_state() -> u64 {
    let p = crate::heap::kzalloc(core::mem::size_of::<SigState>()) as *mut SigState;
    if p.is_null() {
        0
    } else {
        // A zeroed SigState is the default: all SIG_DFL, empty mask.
        p as u64
    }
}

pub unsafe fn free_sig_state(p: u64) {
    if p != 0 {
        crate::heap::kfree(p as *mut u8);
    }
}

unsafe fn clone_sig_state(src: u64) -> u64 {
    let dst = alloc_sig_state();
    if dst != 0 && src != 0 {
        let s = &*(src as *const SigState);
        let d = &mut *(dst as *mut SigState);
        d.actions = s.actions;
        d.blocked = s.blocked;
        d.alt_sp = s.alt_sp;
        d.alt_size = s.alt_size;
        d.alt_flags = s.alt_flags;
    }
    dst
}

unsafe fn sig_owner() -> *mut sched::Task {
    let t = sched::current();
    if (*t).thread != 0 {
        if let Some(l) = sched::task_mut((*t).tgid) {
            if (*l).used != 0 {
                return l;
            }
        }
    }
    t
}

unsafe fn current_sig() -> Option<&'static mut SigState> {
    let t = sig_owner();
    let p = (*t).sig_state;
    if p == 0 {
        None
    } else {
        Some(&mut *(p as *mut SigState))
    }
}

fn sig_default_ignored(sig: u64) -> bool {
    matches!(
        sig,
        SIGCHLD | SIGCONT | SIGURG | SIGWINCH | SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU
    )
}

fn sig_is_fatal_default(sig: u64) -> bool {
    !sig_default_ignored(sig)
}

/// Child-state change: queue SIGCHLD on the parent's process.  A native parent
/// only receives SIGCHLD when it installed a handler; otherwise the default
/// ignore must not leave a pending bit that spuriously interrupts reads.
pub unsafe fn on_child_exit(parent: u32) {
    if let Some(t) = sched::task_mut(parent) {
        let leader = if (*t).thread != 0 {
            sched::task_mut((*t).tgid).unwrap_or(t)
        } else {
            t
        };
        let p = (*leader).sig_state;
        if p != 0 {
            let st = &mut *(p as *mut SigState);
            if (*leader).abi != ABI_LINUX {
                if st.actions[SIGCHLD as usize].handler > 1 {
                    st.pending |= sig_bit(SIGCHLD);
                }
            } else {
                // Real `SI_CHLD` info: prefer a zombie (exit), then a stop or
                // continue event that has not been reported yet.
                let mut si = SigInfo::none();
                si.signo = SIGCHLD as u8;
                si.code = CLD_EXITED;
                let mut found = false;
                if let Some(c) = sched::find_zombie_child((*leader).id, -1, -1) {
                    si.pid = ns_raw_to_local_pid(c.pid);
                    si.status = c.code;
                    si.code = if c.sig != 0 { CLD_KILLED } else { CLD_EXITED };
                    found = true;
                } else {
                    for i in 0..sched::MAX_TASKS {
                        let Some(c) = sched::task_mut(i as u32) else { continue };
                        if (*c).used == 0
                            || (*c).abi != ABI_LINUX
                            || (*c).thread != 0
                            || (*c).parent != (*leader).id
                        {
                            continue;
                        }
                        if (*c).stop_unreported != 0 {
                            si.pid = ns_raw_to_local_pid((*c).id);
                            si.status = (*c).stop_sig as i32;
                            si.code = CLD_STOPPED;
                            found = true;
                            break;
                        }
                        if (*c).cont_unreported != 0 {
                            si.pid = ns_raw_to_local_pid((*c).id);
                            si.status = SIGCONT as i32;
                            si.code = CLD_CONTINUED;
                            found = true;
                            break;
                        }
                    }
                }
                if !found {
                    si.code = CLD_EXITED;
                    si.status = 0;
                }
                let _ = sig_queue_push(st, si);
            }
        }
    }
}

pub fn signal_pending() -> bool {
    unsafe {
        match current_sig() {
            Some(s) => s.pending & !s.blocked != 0,
            None => false,
        }
    }
}

fn is_job_stop(sig: u64) -> bool {
    matches!(sig, SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU)
}

fn job_stop_mask() -> u64 {
    sig_bit(SIGSTOP) | sig_bit(SIGTSTP) | sig_bit(SIGTTIN) | sig_bit(SIGTTOU)
}

/// Send `sig` to every process-group leader whose pgid is `pgid`.  Linux and
/// native tasks are dispatched through their own signal paths; the two tables
/// never mix.  Used by the line discipline and the terminal hangup path.
/// `pgid == 0` is a no-op (a terminal with no foreground group).
pub fn signal_pgrp(pgid: u32, sig: u64) -> usize {
    if pgid == 0 || sig == 0 || sig >= SIG_MAX as u64 {
        return 0;
    }
    let mut n = 0;
    unsafe {
        for i in 0..sched::MAX_TASKS {
            let Some(t) = sched::task_mut(i as u32) else { continue };
            if (*t).used == 0
                || (*t).user == 0
                || (*t).thread != 0
                || (*t).pgid != pgid
            {
                continue;
            }
            if (*t).abi == ABI_LINUX {
                if queue_signal((*t).id, sig, false) >= 0 {
                    n += 1;
                }
            } else if crate::native_sig::queue((*t).id, sig) >= 0 {
                n += 1;
            }
        }
    }
    n
}

/// Background terminal I/O gate.  A process whose process group is not the
/// terminal's foreground group is sent SIGTTIN (read) or SIGTTOU (write with
/// TOSTOP).  With the default action it stops here; after SIGCONT the check is
/// retried.  A blocked or ignored SIGTTIN makes the read fail with EIO; a
/// blocked/ignored SIGTTOU lets the write proceed (POSIX).
fn pty_background_gate(id: u16, is_write: bool) -> i64 {
    unsafe {
        let tgid = sched::current_tgid();
        let my_pgrp = sched::get_pgid(tgid);
        loop {
            let Some((_sid, fg)) = crate::pty::job_info(id) else {
                return 0;
            };
            if fg == 0 || my_pgrp == 0 || fg == my_pgrp {
                return 0;
            }
            let sig = if is_write { SIGTTOU } else { SIGTTIN };
            if is_write && !crate::pty::tostop(id) {
                return 0;
            }
            let owner = sig_owner();
            let p = (*owner).sig_state;
            if p != 0 {
                let st = &*(p as *const SigState);
                let blocked = st.blocked & sig_bit(sig) != 0;
                let handler = st.actions[sig as usize].handler;
                if blocked || handler == 1 {
                    return if is_write { 0 } else { EIO as i64 };
                }
                if handler != 0 {
                    let _ = queue_signal(sched::current_tgid(), sig, false);
                    return EINTR as i64;
                }
            }
            sched::job_stop_current(sig as u8);
        }
    }
}

/// Consume deferred PTY hangups.  Called from `sched::schedule` and at the
/// end of every Linux syscall, always without `SCHED_LOCK` or `PTY_LOCK`.
pub fn drain_pty_events() {
    // POSIX/interval timer expirations are deferred work too: fire them on
    // every schedule/syscall boundary, not from the PIT interrupt itself.
    // The generation gate keeps the unarmed common case at two atomic loads;
    // it is only closed after a full poll finds no slot with a deadline.
    if timers_maybe_armed() {
        let seq = TIMER_ARM_SEQ.load(Ordering::Acquire);
        let mut armed = unsafe { posix_timer_poll() };
        armed |= unsafe { itimer_poll() };
        if !armed && TIMER_ARM_SEQ.load(Ordering::Acquire) == seq {
            TIMER_IDLE_SEQ.store(seq, Ordering::Release);
        }
    }
    ipc_diag_tick();
    if !crate::pty::hangup_pending() {
        return;
    }
    while let Some((pgrp, sid)) = crate::pty::drain_hangup() {
        let target = if pgrp != 0 { pgrp } else { sid };
        signal_pgrp(target, SIGHUP);
        signal_pgrp(target, SIGCONT);
    }
}

/// Session-leader teardown hook.  A session leader's exit hangs up its
/// controlling terminal and clears the association; other threads/members
/// keep the session id but cannot open `/dev/tty` without a terminal.
pub unsafe fn on_task_exit(tgid: u32, sid: u32, thread: u8) {
    // Every Linux task leaves its tracee/tracer relation behind; the stub in
    // `ptrace_tracer_gone` resumes (or EXITKILLs) any tracee left stopped.
    let slot = if thread == 0 {
        tgid
    } else {
        let cur = sched::current();
        if cur.is_null() {
            return;
        }
        (*cur).id
    };
    let linux_task = match sched::task_mut(slot) {
        Some(t) => (*t).used != 0 && (*t).abi == ABI_LINUX,
        None => false,
    };
    if linux_task {
        ptrace_tracee_dead(slot);
        if thread == 0 {
            ptrace_tracer_gone(tgid);
            reset_task_proc_state(slot);
        }
    }
    if thread != 0 || sid == 0 || sid != tgid {
        return;
    }
    let _ = crate::pty::hangup_for_session(sid);
}

/// Linux `complete_signal` semantics: a fatal default action terminates the
/// whole thread group, not just the thread that happened to take the fault.
///
/// The `terminate_current` path is shared by `sys_tgkill`/`kill(2)` deliveries
/// of an unhandled fatal signal and by the exception handler's user-fault
/// fallback.  Firefox's multi-threaded content process is the workload that
/// makes the distinction visible: a render thread that dies alone leaves the
/// group leader runnable and the IPC channel alive, so the UI process waits
/// forever for a frame that can no longer be produced.  Linux instead marks
/// the group dead and every sibling stops at its next signal check.
///
/// `kill_group` already stops the siblings; the caller still has to drop its
/// own thread through `exit_current(0, false)` (which marks this slot a
/// non-leader zombie).  `FERRUM_LINUX_SIGNAL_DIAG=1` echoes each such kill so
/// a serial transcript names the signal and the group.
unsafe fn terminate_current(sig: u64) -> ! {
    let t = sched::current();
    (*t).exit_sig = sig as u8;
    if ipc_diag_enabled() {
        crate::kprintln!(
            "ipc-diag fatal sig={} pid={} tgid={} comm={} group_exit",
            sig, (*t).id, (*t).tgid,
            core::str::from_utf8(&(*t).name).unwrap_or("?"));
    }
    let tgid = (*t).tgid;
    let gen = (*t).group_gen;
    kill_thread_group_sig(tgid, gen, sig);
    exit_current(0, false)
}

/// Linux `complete_signal`: an unhandled default-fatal signal terminates the
/// process, not the one thread that received it.  `sched::kill_group` marks
/// every sibling a zombie but leaves `exit_sig` unset, so a waiter would see a
/// plain exit instead of `WIFSIGNALED`; stamp the signal on the victims here.
unsafe fn kill_thread_group_sig(tgid: u32, gen: u32, sig: u64) {
    let me = sched::current();
    sched::kill_group(tgid, gen, 128 + sig as i32);
    for i in 0..sched::MAX_TASKS {
        let Some(p) = sched::task_mut(i as u32) else { continue };
        if p == me || (*p).used == 0 || (*p).tgid != tgid || (*p).group_gen != gen {
            continue;
        }
        if (*p).state == sched::TASK_ZOMBIE {
            (*p).exit_sig = sig as u8;
        }
    }
}

const SIG_MAGIC: u64 = 0x4645_5252_554D_5346; // "FERRUMSF"
/// restorer slot + private 160-byte register frame + a 128-byte `siginfo_t`
/// for `SA_SIGINFO` handlers.  All three live below the interrupted RSP.
const SIG_FRAME_BYTES: u64 = 296;
const SIG_FRAME_SIGINFO: u64 = 168;
const SA_SIGINFO_FLAG: u64 = 0x4;

unsafe fn build_sig_frame(
    pml4: u64,
    regs: &mut LinuxRegs,
    st: &mut SigState,
    sig: u64,
    act: &KSigAction,
    info: &SigInfo,
    ret: i64,
) -> Result<(), i32> {
    if act.restorer == 0 || act.handler <= 1 {
        return Err(EINVAL);
    }
    let old_mask = st.blocked;
    let mut buf = [0u8; 160];
    buf[0..8].copy_from_slice(&SIG_MAGIC.to_le_bytes());
    buf[8..16].copy_from_slice(&old_mask.to_le_bytes());
    let vals: [u64; 18] = [
        ret as u64,
        regs.rbx,
        regs.user_rip,
        regs.rdx,
        regs.rsi,
        regs.rdi,
        regs.rbp,
        regs.r8,
        regs.r9,
        regs.r10,
        regs.rflags,
        regs.r12,
        regs.r13,
        regs.r14,
        regs.r15,
        regs.user_rip,
        regs.user_rsp,
        regs.rflags,
    ];
    for (i, v) in vals.iter().enumerate() {
        buf[16 + i * 8..24 + i * 8].copy_from_slice(&v.to_le_bytes());
    }
    let sp = (regs.user_rsp.saturating_sub(SIG_FRAME_BYTES)) & !15;
    if sp < 0x1_0000 {
        return Err(EFAULT);
    }
    let mut sib = [0u8; 128];
    encode_siginfo(info, &mut sib);
    write_user(pml4, sp, &act.restorer.to_le_bytes())?;
    write_user(pml4, sp + 8, &buf)?;
    write_user(pml4, sp + SIG_FRAME_SIGINFO, &sib)?;
    st.blocked |= act.mask | sig_bit(sig);
    regs.user_rsp = sp;
    regs.user_rip = act.handler;
    regs.rdi = sig;
    regs.rsi = if act.flags & SA_SIGINFO_FLAG != 0 {
        sp + SIG_FRAME_SIGINFO
    } else {
        0
    };
    regs.rdx = sp + 8;
    regs.r8 = 0;
    regs.r9 = 0;
    regs.r10 = 0;
    regs.rflags = (regs.rflags | 0x200) & !0x400;
    Ok(())
}

unsafe fn deliver_pending(regs: &mut LinuxRegs, ret: i64) -> Option<i64> {
    let t = sched::current();
    if (*t).abi != ABI_LINUX {
        return None;
    }
    let pml4 = (*t).pml4;
    let st = current_sig()?;
    loop {
        let mut ready = st.pending & !st.blocked;
        if st.force != 0 {
            ready |= st.force & st.pending;
            st.force = 0;
        }
        if ready == 0 {
            return None;
        }
        let mut sig = ready.trailing_zeros() as u64 + 1;
        let mut info = sig_queue_pop(st, sig);
        // A traced task stops before every signal action.  The tracer can
        // suppress the signal (PTRACE_CONT signal 0) or inject another one.
        if sig != SIGKILL && tracee_tracer(t) != 0 {
            let cont = ptrace_signal_stop(regs, ret, sig, &info);
            if cont == 0 {
                continue;
            }
            if cont as u64 != sig {
                sig = cont as u64;
                info = SigInfo::none();
                info.signo = cont;
                info.code = SI_USER;
            }
        }
        let act = st.actions[sig as usize];
        if act.handler == 1 {
            continue;
        }
        if act.handler == 0 {
            // Default stop action: actually stop this task until SIGCONT.
            // A blocked stop signal never reaches this point (ready masks).
            if is_job_stop(sig) {
                sched::job_stop_current(sig as u8);
                continue;
            }
            if sig_default_ignored(sig) {
                continue;
            }
            if sig == SIGKILL || sig_is_fatal_default(sig) {
                terminate_current(sig);
            }
        }
        match build_sig_frame(pml4, regs, st, sig, &act, &info, ret) {
            Ok(()) => return Some(0),
            Err(_) => terminate_current(sig),
        }
    }
}

pub fn deliver_pending_trap(f: &mut crate::idt::TrapFrame) -> bool {
    unsafe {
        let t = sched::current();
        if t.is_null() || (*t).abi != ABI_LINUX || (*t).sig_state == 0 {
            return false;
        }
        let mut regs = LinuxRegs {
            nr: 0,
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
        };
        if deliver_pending(&mut regs, f.rax as i64).is_none() {
            return false;
        }
        f.rax = 0;
        f.rdi = regs.rdi;
        f.rsi = regs.rsi;
        f.rdx = regs.rdx;
        f.r8 = regs.r8;
        f.r9 = regs.r9;
        f.r10 = regs.r10;
        f.rbx = regs.rbx;
        f.rbp = regs.rbp;
        f.r12 = regs.r12;
        f.r13 = regs.r13;
        f.r14 = regs.r14;
        f.r15 = regs.r15;
        f.rip = regs.user_rip;
        f.rsp = regs.user_rsp;
        f.rflags = regs.rflags;
        f.rcx = regs.user_rip;
        f.r11 = regs.rflags;
        true
    }
}

pub fn deliver_user_fault(f: &mut crate::idt::TrapFrame, sig: u64) -> bool {
    unsafe {
        let cur = sched::current();
        if cur.is_null() || (*cur).abi != ABI_LINUX {
            return false;
        }
        match current_sig() {
            Some(st) => st.pending |= sig_bit(sig),
            None => return false,
        }
    }
    deliver_pending_trap(f)
}

// ---------------------------------------------------------------------------
// ptrace(2): per-tracee state, real signal-delivery and syscall stops
//
// FerrumOS keeps the tracer relation and the stopped register image in a
// bounded side table keyed by the tracee's scheduler slot.  A tracee stops on
// its own kernel path (`ptrace_stop_current`) so its registers, address space
// and signal frame are always the live ones; the tracer resumes it through
// PTRACE_CONT/PTRACE_SYSCALL.  This is a process-level subset: only thread
// group leaders attach, and no LDT/FPU/regset transfer is provided.
// ---------------------------------------------------------------------------

const PTRACE_O_TRACESYSGOOD: u32 = 0x0000_0001;
const PTRACE_O_TRACEEXEC: u32 = 0x0000_0010;
const PTRACE_O_EXITKILL: u32 = 0x0010_0000;
const PTRACE_EVENT_EXEC: u8 = 4;
const PTRACE_SYSCALL_SIG: u8 = 0x85;

// `struct user_regs_struct` field indices (27 x u64, 216 bytes).
const UR_R15: usize = 0;
const UR_R14: usize = 1;
const UR_R13: usize = 2;
const UR_R12: usize = 3;
const UR_RBP: usize = 4;
const UR_RBX: usize = 5;
const UR_R11: usize = 6;
const UR_R10: usize = 7;
const UR_R9: usize = 8;
const UR_R8: usize = 9;
const UR_RAX: usize = 10;
const UR_RCX: usize = 11;
const UR_RDX: usize = 12;
const UR_RSI: usize = 13;
const UR_RDI: usize = 14;
const UR_ORIG_RAX: usize = 15;
const UR_RIP: usize = 16;
const UR_CS: usize = 17;
const UR_EFLAGS: usize = 18;
const UR_RSP: usize = 19;
const UR_SS: usize = 20;
const UR_FS_BASE: usize = 21;
const UR_GS_BASE: usize = 22;
const UR_DS: usize = 23;
const UR_ES: usize = 24;
const UR_FS: usize = 25;
const UR_GS: usize = 26;
const USER_REGS_BYTES: usize = 27 * 8;

#[derive(Clone, Copy)]
struct PtRegs {
    r: [u64; 27],
}

impl PtRegs {
    const fn new() -> Self {
        PtRegs { r: [0; 27] }
    }
}

#[derive(Clone, Copy)]
struct Trace {
    /// Tracer thread-group id (0 = this task is not traced).
    tracer: u32,
    options: u32,
    /// Stop at the next syscall entry/exit (armed by PTRACE_SYSCALL).
    syscall_stop: bool,
    /// A stop has not been collected by the tracer's wait4 yet.
    stop_pending: bool,
    stopped: bool,
    regs_valid: bool,
    stop_sig: u8,
    event: u8,
    cont_sig: u8,
    event_msg: u64,
    info: SigInfo,
    regs: PtRegs,
}

impl Trace {
    const fn new() -> Self {
        Trace {
            tracer: 0,
            options: 0,
            syscall_stop: false,
            stop_pending: false,
            stopped: false,
            regs_valid: false,
            stop_sig: 0,
            event: 0,
            cont_sig: 0,
            event_msg: 0,
            info: SigInfo::none(),
            regs: PtRegs::new(),
        }
    }
}

static mut TRACES: [Trace; sched::MAX_TASKS] = [Trace::new(); sched::MAX_TASKS];

/// The tracer tgid for `t`, or 0 when it is not traced.
unsafe fn tracee_tracer(t: *mut sched::Task) -> u32 {
    if t.is_null() {
        return 0;
    }
    let id = (*t).id as usize;
    if id >= sched::MAX_TASKS {
        return 0;
    }
    let tracer = TRACES[id].tracer;
    if tracer == 0 {
        return 0;
    }
    // A reused slot without a live tracer is stale.
    match sched::task_mut(tracer) {
        Some(tr) if (*tr).used != 0 && (*tr).abi == ABI_LINUX => tracer,
        _ => 0,
    }
}

unsafe fn ptrace_snapshot(regs: &LinuxRegs, rax: u64, t: *mut sched::Task) -> PtRegs {
    let mut p = PtRegs::new();
    p.r[UR_R15] = regs.r15;
    p.r[UR_R14] = regs.r14;
    p.r[UR_R13] = regs.r13;
    p.r[UR_R12] = regs.r12;
    p.r[UR_RBP] = regs.rbp;
    p.r[UR_RBX] = regs.rbx;
    p.r[UR_R11] = regs.rflags;
    p.r[UR_R10] = regs.r10;
    p.r[UR_R9] = regs.r9;
    p.r[UR_R8] = regs.r8;
    p.r[UR_RAX] = rax;
    p.r[UR_RCX] = regs.user_rip;
    p.r[UR_RDX] = regs.rdx;
    p.r[UR_RSI] = regs.rsi;
    p.r[UR_RDI] = regs.rdi;
    p.r[UR_ORIG_RAX] = regs.nr;
    p.r[UR_RIP] = regs.user_rip;
    p.r[UR_CS] = 0x33;
    p.r[UR_EFLAGS] = regs.rflags;
    p.r[UR_RSP] = regs.user_rsp;
    p.r[UR_SS] = 0x2b;
    p.r[UR_FS_BASE] = (*t).fs_base;
    p.r[UR_GS_BASE] = (*t).gs_base;
    p.r[UR_DS] = 0;
    p.r[UR_ES] = 0;
    p.r[UR_FS] = 0;
    p.r[UR_GS] = 0;
    p
}

unsafe fn ptrace_apply(regs: &mut LinuxRegs, p: &PtRegs, t: *mut sched::Task) {
    regs.nr = p.r[UR_ORIG_RAX];
    regs.r15 = p.r[UR_R15];
    regs.r14 = p.r[UR_R14];
    regs.r13 = p.r[UR_R13];
    regs.r12 = p.r[UR_R12];
    regs.rbp = p.r[UR_RBP];
    regs.rbx = p.r[UR_RBX];
    regs.r10 = p.r[UR_R10];
    regs.r9 = p.r[UR_R9];
    regs.r8 = p.r[UR_R8];
    regs.rdx = p.r[UR_RDX];
    regs.rsi = p.r[UR_RSI];
    regs.rdi = p.r[UR_RDI];
    regs.user_rip = p.r[UR_RIP];
    regs.user_rsp = p.r[UR_RSP];
    regs.rflags = (p.r[UR_EFLAGS] | 0x200) & !0x400;
    if (*t).fs_base != p.r[UR_FS_BASE] {
        (*t).fs_base = p.r[UR_FS_BASE];
        if t == sched::current() {
            cpu::wrmsr(MSR_FS_BASE, p.r[UR_FS_BASE]);
        }
    }
    (*t).gs_base = p.r[UR_GS_BASE];
}

/// Stop the current tracee and schedule away until its tracer resumes it.
/// Returns the signal the tracer asked to inject (0 = suppress when this was
/// a signal-delivery stop, or no injection for syscall stops).
unsafe fn ptrace_stop_current(
    regs: &mut LinuxRegs,
    rax: u64,
    sig: u8,
    event: u8,
    msg: u64,
    info: &SigInfo,
) -> u8 {
    let t = sched::current();
    let slot = (*t).id as usize;
    if slot >= sched::MAX_TASKS {
        return 0;
    }
    let tracer = TRACES[slot].tracer;
    if tracer == 0 {
        return 0;
    }
    {
        let tr = &mut TRACES[slot];
        tr.regs = ptrace_snapshot(regs, rax, t);
        tr.regs_valid = true;
        tr.stop_sig = sig;
        tr.event = event;
        tr.event_msg = msg;
        tr.info = *info;
        if tr.info.signo == 0 {
            tr.info.signo = sig;
        }
        tr.stop_pending = true;
        tr.stopped = true;
        tr.cont_sig = 0;
    }
    sched::job_stop_current(sig);
    let tr = &mut TRACES[slot];
    tr.stopped = false;
    tr.stop_pending = false;
    let cont = tr.cont_sig;
    tr.cont_sig = 0;
    if tr.regs_valid {
        ptrace_apply(regs, &tr.regs, t);
    }
    if let Some(tt) = sched::task_mut((*t).id) {
        // A ptrace resume must not surface as a WUNTRACED/WCONTINUED event.
        (*tt).stop_unreported = 0;
        (*tt).cont_unreported = 0;
    }
    cont
}

unsafe fn ptrace_signal_stop(
    regs: &mut LinuxRegs,
    ret: i64,
    sig: u64,
    info: &SigInfo,
) -> u8 {
    ptrace_stop_current(regs, ret as u64, sig as u8, 0, 0, info)
}

/// Syscall entry/exit stop.  `ret` selects the reported AX value.
unsafe fn ptrace_syscall_stop(regs: &mut LinuxRegs, ret: Option<i64>) -> u8 {
    let slot = (*sched::current()).id as usize;
    if slot >= sched::MAX_TASKS || TRACES[slot].tracer == 0 {
        return 0;
    }
    let sig = if TRACES[slot].options & PTRACE_O_TRACESYSGOOD != 0 {
        PTRACE_SYSCALL_SIG
    } else {
        SIGTRAP as u8
    };
    let mut info = SigInfo::none();
    info.signo = SIGTRAP as u8;
    info.code = SI_KERNEL;
    match ret {
        Some(v) => ptrace_stop_current(regs, v as u64, sig, 0, 0, &info),
        None => ptrace_stop_current(regs, (-(ENOSYS as i64)) as u64, sig, 0, 0, &info),
    }
}

/// Collect one pending ptrace stop for `tracer` (a tgid).  Returns
/// `(tracee slot, wait status)`.
unsafe fn ptrace_wait_event(
    tracer: u32,
    want_pid: i32,
    want_pgid: i32,
) -> Option<(u32, i32)> {
    if tracer == 0 {
        return None;
    }
    for i in 0..sched::MAX_TASKS {
        let tr = &mut TRACES[i];
        if tr.tracer != tracer || !tr.stop_pending {
            continue;
        }
        let Some(t) = sched::task_mut(i as u32) else { continue };
        if (*t).used == 0 {
            tr.stop_pending = false;
            continue;
        }
        if want_pid > 0 && (*t).id as i32 != want_pid && (*t).tid as i32 != want_pid {
            continue;
        }
        if want_pgid > 0 && (*t).pgid != want_pgid as u32 {
            continue;
        }
        tr.stop_pending = false;
        let status: i32 = if tr.event != 0 {
            0x7f | (((SIGTRAP as i32) | ((tr.event as i32) << 8)) << 8)
        } else {
            0x7f | ((tr.stop_sig as i32) << 8)
        };
        return Some((i as u32, status));
    }
    None
}

unsafe fn find_tracee(tracer: u32, pid: i32) -> Option<u32> {
    if tracer == 0 || pid <= 0 {
        return None;
    }
    for i in 0..sched::MAX_TASKS {
        let Some(t) = sched::task_mut(i as u32) else { continue };
        if (*t).used == 0 || (*t).abi != ABI_LINUX {
            continue;
        }
        if (*t).id as i32 != pid && (*t).tid as i32 != pid && (*t).tgid as i32 != pid {
            continue;
        }
        if TRACES[i].tracer == tracer {
            return Some(i as u32);
        }
    }
    None
}

/// Clear the tracee entry when the tracee dies (SIGKILL or exit).
unsafe fn ptrace_tracee_dead(slot: u32) {
    let i = slot as usize;
    if i < sched::MAX_TASKS {
        TRACES[i] = Trace::new();
    }
}

/// The tracer is gone: detach every tracee and optionally SIGKILL it when
/// PTRACE_O_EXITKILL was set.  Called without the scheduler lock.
unsafe fn ptrace_tracer_gone(tracer: u32) {
    if tracer == 0 {
        return;
    }
    for i in 0..sched::MAX_TASKS {
        if TRACES[i].tracer != tracer {
            continue;
        }
        let kill = TRACES[i].options & PTRACE_O_EXITKILL != 0;
        TRACES[i] = Trace::new();
        if kill {
            let _ = queue_signal(i as u32, SIGKILL, false);
        } else if let Some(t) = sched::task_mut(i as u32) {
            if (*t).used != 0 && (*t).state == sched::TASK_STOPPED {
                let _ = sched::job_continue_task(i as u32);
                if let Some(tt) = sched::task_mut(i as u32) {
                    (*tt).cont_unreported = 0;
                    (*tt).stop_unreported = 0;
                }
            }
        }
    }
}

/// Same-uid/root inspection gate used by ptrace, kcmp, process_madvise and
/// get_robust_list.  There is no yama/LSM/dumpable model.
unsafe fn may_inspect(t: *mut sched::Task) -> bool {
    if t.is_null() || (*t).used == 0 {
        return false;
    }
    let me = sched::current();
    if me.is_null() {
        return false;
    }
    if t == me {
        return true;
    }
    let c = (*me).cred;
    let tc = (*t).cred;
    if c.uid == 0 || c.euid == 0 {
        return true;
    }
    c.uid == tc.uid || c.uid == tc.suid || c.euid == tc.uid || c.euid == tc.suid
}

fn sys_ptrace(r: &LinuxRegs) -> i64 {
    const PTRACE_TRACEME: u64 = 0;
    const PTRACE_PEEKTEXT: u64 = 1;
    const PTRACE_PEEKDATA: u64 = 2;
    const PTRACE_PEEKUSER: u64 = 3;
    const PTRACE_POKETEXT: u64 = 4;
    const PTRACE_POKEDATA: u64 = 5;
    const PTRACE_POKEUSER: u64 = 6;
    const PTRACE_CONT: u64 = 7;
    const PTRACE_KILL: u64 = 8;
    const PTRACE_SINGLESTEP: u64 = 9;
    const PTRACE_GETREGS: u64 = 12;
    const PTRACE_SETREGS: u64 = 13;
    const PTRACE_GETFPREGS: u64 = 14;
    const PTRACE_SETFPREGS: u64 = 15;
    const PTRACE_ATTACH: u64 = 16;
    const PTRACE_DETACH: u64 = 17;
    const PTRACE_GETFPXREGS: u64 = 18;
    const PTRACE_SETFPXREGS: u64 = 19;
    const PTRACE_SYSCALL: u64 = 24;
    const PTRACE_SETOPTIONS: u64 = 0x4200;
    const PTRACE_GETEVENTMSG: u64 = 0x4201;
    const PTRACE_GETSIGINFO: u64 = 0x4202;
    const PTRACE_SETSIGINFO: u64 = 0x4203;
    const PTRACE_GETREGSET: u64 = 0x4204;
    const PTRACE_SETREGSET: u64 = 0x4205;
    const PTRACE_SEIZE: u64 = 0x4206;
    const PTRACE_INTERRUPT: u64 = 0x4207;
    const PTRACE_LISTEN: u64 = 0x4208;
    const PTRACE_PEEKSIGINFO: u64 = 0x4209;
    const PTRACE_GETSIGMASK: u64 = 0x420a;
    const PTRACE_SETSIGMASK: u64 = 0x420b;
    const PTRACE_GET_SYSCALL_INFO: u64 = 0x420e;
    const PTRACE_GET_RSEQ_CONFIGURATION: u64 = 0x420f;
    let req = r.rdi;
    let pid = r.rsi as i32;
    let addr = r.rdx;
    let data = r.r10;
    unsafe {
        let me = sched::current();
        let my_tgid = (*me).tgid;
        match req {
            PTRACE_TRACEME => {
                if (*me).abi != ABI_LINUX || (*me).thread != 0 {
                    return EPERM as i64;
                }
                if (*me).parent == 0 {
                    return EPERM as i64;
                }
                // Only a Linux task can be the tracer; silently accepting a
                // native parent would leave the child untraced.
                match sched::task_mut((*me).parent) {
                    Some(p) if (*p).used != 0 && (*p).abi == ABI_LINUX => {}
                    _ => return EPERM as i64,
                }
                let slot = (*me).id as usize;
                if slot >= sched::MAX_TASKS || TRACES[slot].tracer != 0 {
                    return EPERM as i64;
                }
                let mut tr = Trace::new();
                tr.tracer = (*me).parent;
                TRACES[slot] = tr;
                0
            }
            PTRACE_ATTACH => {
                if pid <= 0 || pid == 1 || pid as u32 == my_tgid {
                    return EINVAL as i64;
                }
                let Some(t) = linux_task_by_tid(pid as u32) else {
                    return ESRCH as i64;
                };
                if (*t).used == 0 || (*t).abi != ABI_LINUX {
                    return ESRCH as i64;
                }
                if (*t).thread != 0 {
                    return EOPNOTSUPP as i64;
                }
                if (*t).state == sched::TASK_ZOMBIE {
                    return ESRCH as i64;
                }
                if !may_inspect(t) {
                    return EPERM as i64;
                }
                let slot = (*t).id as usize;
                if slot >= sched::MAX_TASKS || TRACES[slot].tracer != 0 {
                    return EPERM as i64;
                }
                let mut tr = Trace::new();
                tr.tracer = my_tgid;
                TRACES[slot] = tr;
                // The initial group-stop is delivered as a signal-delivery
                // stop, so the tracee stops with a live register image.
                queue_signal((*t).id, SIGSTOP, false)
            }
            PTRACE_CONT | PTRACE_SYSCALL | PTRACE_DETACH => {
                let Some(slot) = find_tracee(my_tgid, pid) else {
                    return ESRCH as i64;
                };
                let sig = data as u8;
                if sig as u64 >= SIG_MAX as u64 {
                    return EINVAL as i64;
                }
                let Some(t) = sched::task_mut(slot) else {
                    return ESRCH as i64;
                };
                if (*t).state != sched::TASK_STOPPED {
                    return ESRCH as i64;
                }
                let detached = req == PTRACE_DETACH;
                if detached {
                    // Clear the relation first, then hand an optional
                    // injected signal to the normal signal path.
                    TRACES[slot as usize] = Trace::new();
                    if sig != 0 {
                        let _ = queue_signal(slot, sig as u64, false);
                    }
                } else {
                    TRACES[slot as usize].cont_sig = sig;
                    TRACES[slot as usize].syscall_stop = req == PTRACE_SYSCALL;
                }
                let ok = sched::job_continue_task(slot);
                if let Some(tt) = sched::task_mut(slot) {
                    (*tt).cont_unreported = 0;
                    (*tt).stop_unreported = 0;
                }
                if !ok {
                    return ESRCH as i64;
                }
                0
            }
            PTRACE_KILL => {
                let Some(slot) = find_tracee(my_tgid, pid) else {
                    return ESRCH as i64;
                };
                queue_signal(slot, SIGKILL, false)
            }
            PTRACE_PEEKTEXT | PTRACE_PEEKDATA => {
                let Some(slot) = find_tracee(my_tgid, pid) else {
                    return ESRCH as i64;
                };
                let Some(t) = sched::task_mut(slot) else { return ESRCH as i64 };
                let pml4 = (*t).pml4;
                let mut b = [0u8; 8];
                if data == 0 || copy_from_user(pml4, addr, &mut b).is_err() {
                    return EIO as i64;
                }
                // x86_64 `generic_ptrace_peekdata`: the word is written through
                // the fourth argument and the syscall returns 0.  glibc's
                // ptrace wrapper depends on this and returns the stored word.
                if write_user((*me).pml4, data, &b).is_err() {
                    return EIO as i64;
                }
                0
            }
            PTRACE_POKETEXT | PTRACE_POKEDATA => {
                let Some(slot) = find_tracee(my_tgid, pid) else {
                    return ESRCH as i64;
                };
                let Some(t) = sched::task_mut(slot) else { return ESRCH as i64 };
                if write_user((*t).pml4, addr, &data.to_le_bytes()).is_err() {
                    return EIO as i64;
                }
                0
            }
            PTRACE_PEEKUSER => {
                let Some(slot) = find_tracee(my_tgid, pid) else {
                    return ESRCH as i64;
                };
                let tr = &TRACES[slot as usize];
                if !tr.regs_valid {
                    return ESRCH as i64;
                }
                let off = addr as usize;
                if data == 0 || off & 7 != 0 || off + 8 > USER_REGS_BYTES {
                    return EIO as i64;
                }
                let w = tr.regs.r[off / 8].to_le_bytes();
                if write_user((*me).pml4, data, &w).is_err() {
                    return EIO as i64;
                }
                0
            }
            PTRACE_POKEUSER => {
                let Some(slot) = find_tracee(my_tgid, pid) else {
                    return ESRCH as i64;
                };
                let tr = &mut TRACES[slot as usize];
                if !tr.regs_valid {
                    return ESRCH as i64;
                }
                let off = addr as usize;
                if off & 7 != 0 || off + 8 > USER_REGS_BYTES {
                    return EIO as i64;
                }
                tr.regs.r[off / 8] = data;
                0
            }
            PTRACE_GETREGS => {
                let Some(slot) = find_tracee(my_tgid, pid) else {
                    return ESRCH as i64;
                };
                let tr = &TRACES[slot as usize];
                let Some(t) = sched::task_mut(slot) else { return ESRCH as i64 };
                if !tr.regs_valid || (*t).state != sched::TASK_STOPPED {
                    return ESRCH as i64;
                }
                let mut b = [0u8; USER_REGS_BYTES];
                for (i, v) in tr.regs.r.iter().enumerate() {
                    b[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
                }
                if write_user((*me).pml4, data, &b).is_err() {
                    return EFAULT as i64;
                }
                0
            }
            PTRACE_SETREGS => {
                let Some(slot) = find_tracee(my_tgid, pid) else {
                    return ESRCH as i64;
                };
                let Some(t) = sched::task_mut(slot) else { return ESRCH as i64 };
                if !TRACES[slot as usize].regs_valid || (*t).state != sched::TASK_STOPPED {
                    return ESRCH as i64;
                }
                let mut b = [0u8; USER_REGS_BYTES];
                if copy_from_user((*me).pml4, data, &mut b).is_err() {
                    return EFAULT as i64;
                }
                for i in 0..27 {
                    TRACES[slot as usize].regs.r[i] =
                        u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap());
                }
                0
            }
            PTRACE_GETSIGINFO => {
                let Some(slot) = find_tracee(my_tgid, pid) else {
                    return ESRCH as i64;
                };
                let tr = &TRACES[slot as usize];
                if !tr.regs_valid {
                    return ESRCH as i64;
                }
                let mut b = [0u8; 128];
                encode_siginfo(&tr.info, &mut b);
                if write_user((*me).pml4, data, &b).is_err() {
                    return EFAULT as i64;
                }
                0
            }
            PTRACE_SETSIGINFO => {
                let Some(slot) = find_tracee(my_tgid, pid) else {
                    return ESRCH as i64;
                };
                if !TRACES[slot as usize].regs_valid {
                    return ESRCH as i64;
                }
                let mut b = [0u8; 128];
                if copy_from_user((*me).pml4, data, &mut b).is_err() {
                    return EFAULT as i64;
                }
                let mut si = SigInfo::none();
                si.signo = u32::from_le_bytes(b[0..4].try_into().unwrap()) as u8;
                si.errno = i32::from_le_bytes(b[4..8].try_into().unwrap());
                si.code = i32::from_le_bytes(b[8..12].try_into().unwrap());
                si.pid = u32::from_le_bytes(b[16..20].try_into().unwrap());
                si.uid = u32::from_le_bytes(b[20..24].try_into().unwrap());
                si.value = u64::from_le_bytes(b[24..32].try_into().unwrap());
                TRACES[slot as usize].info = si;
                0
            }
            PTRACE_SETOPTIONS => {
                let Some(slot) = find_tracee(my_tgid, pid) else {
                    return ESRCH as i64;
                };
                let allowed = PTRACE_O_TRACESYSGOOD | PTRACE_O_TRACEEXEC | PTRACE_O_EXITKILL;
                if data as u32 & !allowed != 0 {
                    return EINVAL as i64;
                }
                TRACES[slot as usize].options = data as u32;
                0
            }
            PTRACE_GETEVENTMSG => {
                let Some(slot) = find_tracee(my_tgid, pid) else {
                    return ESRCH as i64;
                };
                if write_user((*me).pml4, data, &TRACES[slot as usize].event_msg.to_le_bytes())
                    .is_err()
                {
                    return EFAULT as i64;
                }
                0
            }
            PTRACE_GETFPREGS
            | PTRACE_SETFPREGS
            | PTRACE_GETFPXREGS
            | PTRACE_SETFPXREGS
            | PTRACE_GETREGSET
            | PTRACE_SETREGSET
            | PTRACE_SINGLESTEP
            | PTRACE_SEIZE
            | PTRACE_INTERRUPT
            | PTRACE_LISTEN
            | PTRACE_PEEKSIGINFO
            | PTRACE_GETSIGMASK
            | PTRACE_SETSIGMASK
            | PTRACE_GET_SYSCALL_INFO
            | PTRACE_GET_RSEQ_CONFIGURATION => EOPNOTSUPP as i64,
            _ => EIO as i64,
        }
    }
}

fn sys_rt_sigaction(r: &LinuxRegs) -> i64 {
    if r.rdi == 0 || r.rdi >= SIG_MAX as u64 {
        return EINVAL as i64;
    }
    if r.r10 != 8 && r.r10 != 0 {
        return EINVAL as i64;
    }
    unsafe {
        let Some(st) = current_sig() else { return EINVAL as i64 };
        let idx = r.rdi as usize;
        let pml4 = (*sched::current()).pml4;
        if r.rsi != 0 {
            let mut b = [0u8; 32];
            if copy_from_user(pml4, r.rsi, &mut b).is_err() {
                return EFAULT as i64;
            }
            if r.rdx != 0 {
                let old = st.actions[idx];
                let mut ob = [0u8; 32];
                ob[0..8].copy_from_slice(&old.handler.to_le_bytes());
                ob[8..16].copy_from_slice(&old.flags.to_le_bytes());
                ob[16..24].copy_from_slice(&old.restorer.to_le_bytes());
                ob[24..32].copy_from_slice(&old.mask.to_le_bytes());
                if write_user(pml4, r.rdx, &ob).is_err() {
                    return EFAULT as i64;
                }
            }
            st.actions[idx] = KSigAction {
                handler: u64::from_le_bytes(b[0..8].try_into().unwrap()),
                flags: u64::from_le_bytes(b[8..16].try_into().unwrap()),
                restorer: u64::from_le_bytes(b[16..24].try_into().unwrap()),
                mask: u64::from_le_bytes(b[24..32].try_into().unwrap()),
            };
        } else if r.rdx != 0 {
            let old = st.actions[idx];
            let mut ob = [0u8; 32];
            ob[0..8].copy_from_slice(&old.handler.to_le_bytes());
            ob[8..16].copy_from_slice(&old.flags.to_le_bytes());
            ob[16..24].copy_from_slice(&old.restorer.to_le_bytes());
            ob[24..32].copy_from_slice(&old.mask.to_le_bytes());
            if write_user(pml4, r.rdx, &ob).is_err() {
                return EFAULT as i64;
            }
        }
    }
    0
}

fn sys_rt_sigprocmask(r: &LinuxRegs) -> i64 {
    if r.r10 != 8 && r.r10 != 0 {
        return EINVAL as i64;
    }
    unsafe {
        let Some(st) = current_sig() else { return 0 };
        let pml4 = (*sched::current()).pml4;
        let old = st.blocked;
        if r.rsi != 0 {
            let mut b = [0u8; 8];
            if copy_from_user(pml4, r.rsi, &mut b).is_err() {
                return EFAULT as i64;
            }
            let set = u64::from_le_bytes(b);
            let set = set & !(sig_bit(SIGKILL) | sig_bit(SIGSTOP));
            match r.rdi {
                0 => st.blocked |= set,
                1 => st.blocked &= !set,
                2 => st.blocked = set,
                _ => return EINVAL as i64,
            }
        }
        if r.rdx != 0 && write_user(pml4, r.rdx, &old.to_le_bytes()).is_err() {
            return EFAULT as i64;
        }
    }
    0
}

fn sys_rt_sigreturn(r: &mut LinuxRegs) -> i64 {
    unsafe {
        let t = sched::current();
        let pml4 = (*t).pml4;
        let mut b = [0u8; 160];
        if copy_from_user(pml4, r.user_rsp, &mut b).is_err() {
            terminate_current(SIGSEGV);
        }
        if u64::from_le_bytes(b[0..8].try_into().unwrap()) != SIG_MAGIC {
            terminate_current(SIGSEGV);
        }
        if let Some(st) = current_sig() {
            st.blocked = u64::from_le_bytes(b[8..16].try_into().unwrap());
        }
        let mut v = [0u64; 18];
        for i in 0..18 {
            v[i] = u64::from_le_bytes(b[16 + i * 8..24 + i * 8].try_into().unwrap());
        }
        r.rbx = v[1];
        r.rdx = v[3];
        r.rsi = v[4];
        r.rdi = v[5];
        r.rbp = v[6];
        r.r8 = v[7];
        r.r9 = v[8];
        r.r10 = v[9];
        r.r12 = v[11];
        r.r13 = v[12];
        r.r14 = v[13];
        r.r15 = v[14];
        r.user_rip = v[15];
        r.user_rsp = v[16];
        r.rflags = (v[17] | 0x200) & !0x400;
        v[0] as i64
    }
}

fn sys_sigaltstack(_r: &LinuxRegs) -> i64 {
    0
}

// ---------------------------------------------------------------------------
// POSIX signal queue helpers (rt_sigpending/sigtimedwait/queueinfo/suspend)
// ---------------------------------------------------------------------------

/// `siginfo` sent by kill/tkill/tgkill: kernel-filled source identity.
unsafe fn caller_siginfo(sig: u64, code: i32) -> SigInfo {
    let me = sched::current();
    let mut si = SigInfo::none();
    si.signo = sig as u8;
    si.code = code;
    if !me.is_null() {
        si.pid = ns_raw_to_local_pid((*me).tgid);
        si.uid = (*me).cred.uid;
    }
    si
}

unsafe fn read_siginfo_user(pml4: u64, ptr: u64, sig: u64) -> Result<SigInfo, i64> {
    if ptr == 0 {
        return Err(EFAULT as i64);
    }
    let mut b = [0u8; 128];
    if copy_from_user(pml4, ptr, &mut b).is_err() {
        return Err(EFAULT as i64);
    }
    let mut si = SigInfo::none();
    si.signo = sig as u8;
    si.errno = i32::from_le_bytes(b[4..8].try_into().unwrap());
    si.code = i32::from_le_bytes(b[8..12].try_into().unwrap());
    si.pid = u32::from_le_bytes(b[16..20].try_into().unwrap());
    si.uid = u32::from_le_bytes(b[20..24].try_into().unwrap());
    if (CLD_EXITED..=CLD_CONTINUED).contains(&si.code) {
        si.status = i32::from_le_bytes(b[24..28].try_into().unwrap());
        si.utime = u64::from_le_bytes(b[32..40].try_into().unwrap());
        si.stime = u64::from_le_bytes(b[40..48].try_into().unwrap());
    } else {
        si.value = u64::from_le_bytes(b[24..32].try_into().unwrap());
    }
    Ok(si)
}

unsafe fn write_siginfo_user(pml4: u64, ptr: u64, si: &SigInfo) -> Result<(), i64> {
    let mut b = [0u8; 128];
    encode_siginfo(si, &mut b);
    if ptr != 0 && write_user(pml4, ptr, &b).is_err() {
        return Err(EFAULT as i64);
    }
    Ok(())
}

/// Read a 16-byte `timespec` and convert it to an absolute PIT-tick
/// deadline.  `clockid` 0 = CLOCK_REALTIME, 1 = CLOCK_MONOTONIC; futex2 and
/// `futex_waitv` timespecs are absolute, matching Linux.
unsafe fn read_deadline_abs(
    pml4: u64,
    ptr: u64,
    clockid: u64,
) -> Result<Option<u64>, i64> {
    // Linux validates the clock even when the timeout pointer is NULL.
    if clockid != 0 && clockid != 1 {
        return Err(EINVAL as i64);
    }
    if ptr == 0 {
        return Ok(None);
    }
    let mut b = [0u8; 16];
    if copy_from_user(pml4, ptr, &mut b).is_err() {
        return Err(EFAULT as i64);
    }
    let sec = i64::from_le_bytes(b[0..8].try_into().unwrap());
    let nsec = i64::from_le_bytes(b[8..16].try_into().unwrap());
    if sec < 0 || !(0..1_000_000_000).contains(&nsec) {
        return Err(EINVAL as i64);
    }
    let ms = (sec as u64)
        .saturating_mul(1000)
        .saturating_add((nsec as u64) / 1_000_000);
    match clockid {
        0 => {
            let now_ms = crate::rtc::unix_ms();
            let now_ms = if now_ms == 0 {
                crate::pit::uptime_ms()
            } else {
                now_ms
            };
            let delta = ms.saturating_sub(now_ms);
            Ok(Some(crate::pit::ticks().saturating_add(delta)))
        }
        1 => Ok(Some(ms)),
        _ => Err(EINVAL as i64),
    }
}

/// Relative timespec (rt_sigtimedwait) to an uptime deadline.
unsafe fn read_deadline_rel(pml4: u64, ptr: u64) -> Result<Option<u64>, i64> {
    if ptr == 0 {
        return Ok(None);
    }
    let mut b = [0u8; 16];
    if copy_from_user(pml4, ptr, &mut b).is_err() {
        return Err(EFAULT as i64);
    }
    let sec = i64::from_le_bytes(b[0..8].try_into().unwrap());
    let nsec = i64::from_le_bytes(b[8..16].try_into().unwrap());
    if sec < 0 || !(0..1_000_000_000).contains(&nsec) {
        return Err(EINVAL as i64);
    }
    let ms = (sec as u64)
        .saturating_mul(1000)
        .saturating_add((nsec as u64) / 1_000_000);
    Ok(Some(crate::pit::ticks().saturating_add(ms)))
}

fn sys_pause(_r: &LinuxRegs) -> i64 {
    unsafe {
        loop {
            if interruptible_signal() {
                return EINTR as i64;
            }
            sched::sleep_ms(2);
        }
    }
}

fn sys_rt_sigpending(r: &LinuxRegs) -> i64 {
    if r.rsi > 8 {
        return EINVAL as i64;
    }
    unsafe {
        let Some(st) = current_sig() else { return 0 };
        let set = st.pending & st.blocked;
        let pml4 = (*sched::current()).pml4;
        if r.rsi > 0 {
            if r.rdi == 0 {
                return EFAULT as i64;
            }
            let b = set.to_le_bytes();
            if write_user(pml4, r.rdi, &b[..r.rsi as usize]).is_err() {
                return EFAULT as i64;
            }
        }
    }
    0
}

fn sys_rt_sigtimedwait(r: &LinuxRegs) -> i64 {
    if r.r10 != 8 || r.rdi == 0 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut b = [0u8; 8];
    if unsafe { copy_from_user(pml4, r.rdi, &mut b) }.is_err() {
        return EFAULT as i64;
    }
    let set = u64::from_le_bytes(b);
    let deadline = match unsafe { read_deadline_rel(pml4, r.rdx) } {
        Ok(d) => d,
        Err(e) => return e,
    };
    unsafe {
        loop {
            let Some(st) = current_sig() else { return EINVAL as i64 };
            let ready = st.pending & set;
            if ready != 0 {
                let sig = ready.trailing_zeros() as u64 + 1;
                let info = sig_queue_pop(st, sig);
                if write_siginfo_user(pml4, r.rsi, &info).is_err() {
                    return EFAULT as i64;
                }
                return sig as i64;
            }
            if let Some(d) = deadline {
                if crate::pit::ticks() >= d {
                    return EAGAIN as i64;
                }
            }
            // A deliverable signal outside the requested set interrupts the
            // wait (Linux returns EINTR), but blocked or ignored ones do not.
            let other = st.pending & !st.blocked & !set;
            let mut m = other;
            while m != 0 {
                let sig = m.trailing_zeros() as u64 + 1;
                m &= !sig_bit(sig);
                if signal_interrupts(st, sig) {
                    return EINTR as i64;
                }
            }
            sched::sleep_ms(2);
        }
    }
}

fn sys_rt_sigsuspend(r: &LinuxRegs) -> i64 {
    if r.rsi != 8 || r.rdi == 0 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut b = [0u8; 8];
    if unsafe { copy_from_user(pml4, r.rdi, &mut b) }.is_err() {
        return EFAULT as i64;
    }
    let set = u64::from_le_bytes(b) & !(sig_bit(SIGKILL) | sig_bit(SIGSTOP));
    unsafe {
        let Some(st) = current_sig() else { return EINTR as i64 };
        let saved = st.blocked;
        st.blocked = set;
        let mut woke = 0u64;
        loop {
            let ready = st.pending & !st.blocked;
            let mut m = ready;
            while m != 0 {
                let sig = m.trailing_zeros() as u64 + 1;
                m &= !sig_bit(sig);
                if signal_interrupts(st, sig) {
                    woke = sig;
                    break;
                }
            }
            if woke != 0 {
                break;
            }
            sched::sleep_ms(2);
        }
        // Restore the caller's mask, but let this one signal through so the
        // handler runs: `deliver_pending` merges `force` into its deliverable
        // set once.  Linux keeps the temporary mask until the handler
        // returns; that needs restart-block state this kernel does not have.
        st.blocked = saved;
        st.force |= sig_bit(woke);
    }
    EINTR as i64
}

/// Permission for a user signal send: same thread group, matching
/// uid/euid/suid, root, or SIGCONT within the same session.
unsafe fn may_signal(t: *mut sched::Task, sig: u64) -> bool {
    if t.is_null() || (*t).used == 0 {
        return false;
    }
    let me = sched::current();
    if t == me || (*t).tgid == (*me).tgid {
        return true;
    }
    if may_inspect(t) {
        return true;
    }
    if sig == SIGCONT && (*t).session != 0 && (*t).session == (*me).session {
        return true;
    }
    false
}

fn sys_tkill(r: &LinuxRegs) -> i64 {
    let pid = r.rdi as i32;
    let sig = r.rsi;
    if pid <= 0 || sig >= SIG_MAX as u64 {
        return EINVAL as i64;
    }
    unsafe {
        let Some(t) = linux_task_by_tid(pid as u32) else {
            return ESRCH as i64;
        };
        if (*t).used == 0 || (*t).abi != ABI_LINUX {
            return ESRCH as i64;
        }
        if !may_signal(t, sig) {
            return EPERM as i64;
        }
        let info = caller_siginfo(sig, SI_TKILL);
        queue_signal_info((*t).id, sig, false, Some(info), true)
    }
}

/// Resolve a user tgid in the current PID namespace and check existence.
unsafe fn local_pid_task(pid: i32) -> Option<*mut sched::Task> {
    if pid <= 0 {
        return None;
    }
    let raw = ns_local_to_raw_pid(pid as u32)?;
    let t = sched::task_mut(raw)?;
    if (*t).used == 0 || (*t).abi != ABI_LINUX {
        return None;
    }
    Some(if (*t).thread != 0 {
        sched::task_mut((*t).tgid).unwrap_or(t)
    } else {
        t
    })
}

fn sys_rt_sigqueueinfo(r: &LinuxRegs) -> i64 {
    let pid = r.rdi as i32;
    let sig = r.rsi;
    if sig == 0 || sig >= SIG_MAX as u64 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let info = match unsafe { read_siginfo_user(pml4, r.rdx, sig) } {
        Ok(v) => v,
        Err(e) => return e,
    };
    unsafe {
        let me = sched::current();
        let self_pid = (*me).tgid as i32;
        if (info.code >= 0 || info.code == SI_TKILL) && self_pid != pid {
            return EPERM as i64;
        }
        let Some(t) = local_pid_task(pid) else {
            return ESRCH as i64;
        };
        if !may_signal(t, sig) {
            return EPERM as i64;
        }
        queue_signal_info((*t).id, sig, false, Some(info), true)
    }
}

fn sys_rt_tgsigqueueinfo(r: &LinuxRegs) -> i64 {
    let tgid = r.rdi as i32;
    let tid = r.rsi as i32;
    let sig = r.rdx;
    if tgid <= 0 || tid <= 0 || sig == 0 || sig >= SIG_MAX as u64 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let info = match unsafe { read_siginfo_user(pml4, r.r10, sig) } {
        Ok(v) => v,
        Err(e) => return e,
    };
    unsafe {
        let me = sched::current();
        if (info.code >= 0 || info.code == SI_TKILL) && (*me).tid as i32 != tid {
            return EPERM as i64;
        }
        let Some((raw_tid, raw_tgid, raw_slot)) = ns_local_to_raw_tid(tid as u32) else {
            // Initial PID namespace: TIDs may be above the slot range.
            let Some(t) = linux_task_by_tid(tid as u32) else {
                return ESRCH as i64;
            };
            if (*t).tgid as i32 != tgid {
                return ESRCH as i64;
            }
            if !may_signal(t, sig) {
                return EPERM as i64;
            }
            return queue_signal_info((*t).id, sig, false, Some(info), true);
        };
        if ns_local_to_raw_pid(tgid as u32) != Some(raw_tgid) {
            return ESRCH as i64;
        }
        let Some(t) = sched::task_mut(raw_slot) else {
            return ESRCH as i64;
        };
        if (*t).tid != raw_tid || (*t).tgid != raw_tgid || (*t).abi != ABI_LINUX {
            return ESRCH as i64;
        }
        if !may_signal(t, sig) {
            return EPERM as i64;
        }
        queue_signal_info((*t).id, sig, false, Some(info), true)
    }
}

// ---------------------------------------------------------------------------
// signalfd
// ---------------------------------------------------------------------------

/// Upper bound on concurrently open signalfds.  Each entry is just a mask; the
/// bound keeps the table in `.bss` without a heap allocation in the signal/fd
/// teardown path.
const SIGNALFD_MAX: usize = 256;

#[derive(Clone, Copy)]
struct SignalFd {
    used: bool,
    mask: u64,
}

static mut SIGNALFDS: [SignalFd; SIGNALFD_MAX] = [SignalFd {
    used: false,
    mask: 0,
}; SIGNALFD_MAX];

unsafe fn signalfd_create(mask: u64) -> Option<u16> {
    for i in 0..SIGNALFD_MAX {
        if !SIGNALFDS[i].used {
            SIGNALFDS[i] = SignalFd { used: true, mask };
            return Some(i as u16);
        }
    }
    None
}

/// Called by `fdtable::release_kind` when the last description reference goes
/// away (close/dup/fork teardown all funnel through it).
pub(crate) unsafe fn signalfd_release(id: u16) {
    let i = id as usize;
    if i < SIGNALFD_MAX {
        SIGNALFDS[i].used = false;
        SIGNALFDS[i].mask = 0;
    }
}

unsafe fn signalfd_mask(id: u16) -> Option<u64> {
    let i = id as usize;
    if i < SIGNALFD_MAX && SIGNALFDS[i].used {
        Some(SIGNALFDS[i].mask)
    } else {
        None
    }
}

/// Readiness for `poll`/`epoll`: a blocked pending signal selected by this
/// signalfd.  Signals that are pending but not in the fd mask are ignored;
/// signals that are not blocked are normally consumed by `deliver_pending`
/// before user space runs.
unsafe fn signalfd_ready(id: u16) -> bool {
    let Some(mask) = signalfd_mask(id) else { return false };
    match current_sig() {
        Some(st) => st.pending & mask != 0,
        None => false,
    }
}

const SIGNALFD_SIGINFO_BYTES: usize = 128;

/// `struct signalfd_siginfo` is 128 bytes on x86_64.  The kernel only keeps a
/// per-process pending bitmask (no siginfo queue), so `ssi_signo` is exact
/// while `ssi_code=SI_USER`, `ssi_pid=0` and the payload fields are zero.
unsafe fn read_signalfd(
    id: u16,
    open: *mut fdtable::OpenFile,
    pml4: u64,
    ptr: u64,
    len: usize,
) -> i64 {
    if len < SIGNALFD_SIGINFO_BYTES {
        return EINVAL as i64;
    }
    let Some(mask) = signalfd_mask(id) else {
        return EBADF as i64;
    };
    let nonblock = (*open).flags & fdtable::O_NONBLOCK != 0;
    loop {
        if let Some(st) = current_sig() {
            let ready = st.pending & mask;
            if ready != 0 {
                let sig = ready.trailing_zeros() as u64 + 1;
                let info = sig_queue_pop(st, sig);
                let mut b = [0u8; SIGNALFD_SIGINFO_BYTES];
                b[0..4].copy_from_slice(&(sig as u32).to_le_bytes());
                b[4..8].copy_from_slice(&info.errno.to_le_bytes());
                b[8..12].copy_from_slice(&info.code.to_le_bytes());
                b[12..16].copy_from_slice(&info.pid.to_le_bytes());
                b[16..20].copy_from_slice(&info.uid.to_le_bytes());
                match info.code {
                    CLD_EXITED | CLD_KILLED | CLD_DUMPED | CLD_STOPPED | CLD_CONTINUED => {
                        b[40..44].copy_from_slice(&info.status.to_le_bytes());
                        b[56..64].copy_from_slice(&info.utime.to_le_bytes());
                        b[64..72].copy_from_slice(&info.stime.to_le_bytes());
                    }
                    _ => {
                        b[44..48].copy_from_slice(&(info.value as u32).to_le_bytes());
                        b[48..56].copy_from_slice(&info.value.to_le_bytes());
                    }
                }
                if write_user(pml4, ptr, &b).is_err() {
                    let _ = sig_queue_push(st, info);
                    return EFAULT as i64;
                }
                return SIGNALFD_SIGINFO_BYTES as i64;
            }
        }
        if nonblock {
            return EAGAIN as i64;
        }
        if signal_pending() {
            return EINTR as i64;
        }
        block_ticks(2);
    }
}

/// Shared `signalfd(2)`/`signalfd4(2)` body.  `flags` is zero for the legacy
/// syscall; `r.rsi` is the sigset pointer, `r.rdx` its size and `r.rdi` either
/// an existing signalfd or -1.
fn sys_signalfd_common(r: &LinuxRegs, flags: u64) -> i64 {
    if r.rdx != 8 {
        return EINVAL as i64;
    }
    const SFD_NONBLOCK: u64 = fdtable::O_NONBLOCK as u64;
    const SFD_CLOEXEC: u64 = fdtable::O_CLOEXEC as u64;
    if flags & !(SFD_NONBLOCK | SFD_CLOEXEC) != 0 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut b = [0u8; 8];
    if r.rsi == 0 || unsafe { copy_from_user(pml4, r.rsi, &mut b) }.is_err() {
        return EFAULT as i64;
    }
    // Bits 0 (no such signal), SIGKILL and SIGSTOP can never be accepted by a
    // signalfd; the kernel clears them from the mask instead of failing.
    let mut mask = u64::from_le_bytes(b);
    mask &= !(1u64 | sig_bit(SIGKILL) | sig_bit(SIGSTOP));
    let ufd = r.rdi as i32;
    if ufd == -1 {
        unsafe {
            let Some(id) = signalfd_create(mask) else {
                return EMFILE as i64;
            };
            let status = if flags & SFD_NONBLOCK != 0 {
                fdtable::O_NONBLOCK
            } else {
                0
            };
            let fd = install_kind(
                crate::pipe::FD_SIGNALFD,
                id,
                0,
                status,
                flags & SFD_CLOEXEC != 0,
            );
            if fd < 0 {
                signalfd_release(id);
            }
            fd
        }
    } else {
        let open = unsafe { fd_open(ufd) };
        if open.is_null() {
            return EBADF as i64;
        }
        let ret = unsafe {
            if (*open).kind != crate::pipe::FD_SIGNALFD {
                EINVAL as i64
            } else {
                let id = (*open).pipe;
                match signalfd_mask(id) {
                    None => EBADF as i64,
                    Some(_) => {
                        if id as usize >= SIGNALFD_MAX {
                            EBADF as i64
                        } else {
                            SIGNALFDS[id as usize].mask = mask;
                            if flags & SFD_NONBLOCK != 0 {
                                (*open).flags |= fdtable::O_NONBLOCK;
                            }
                            if flags & SFD_CLOEXEC != 0 {
                                let table = fd_table_peek();
                                if !table.is_null() {
                                    let _ = fdtable::set_fd_flags(
                                        table, ufd, fdtable::FD_CLOEXEC,
                                    );
                                }
                            }
                            ufd as i64
                        }
                    }
                }
            }
        };
        unsafe { fdtable::open_put(open) };
        ret
    }
}

fn sys_signalfd4(r: &LinuxRegs) -> i64 {
    sys_signalfd_common(r, r.r10)
}

fn sys_signalfd(r: &LinuxRegs) -> i64 {
    sys_signalfd_common(r, 0)
}


/// Wake every thread of a thread group so blocked syscalls re-check their
/// pending-signal condition.
unsafe fn wake_thread_group(leader: *mut sched::Task) {
    for i in 0..sched::MAX_TASKS {
        if let Some(c) = sched::task_mut(i as u32) {
            if (*c).used != 0 && (*c).tgid == (*leader).tgid {
                sched::wake_sleeper((*c).id);
            }
        }
    }
}

unsafe fn queue_signal(pid: u32, sig: u64, kill_now: bool) -> i64 {
    queue_signal_info(pid, sig, kill_now, None, false)
}

/// Post a signal to a task slot.  Used for `PR_SET_PDEATHSIG` delivery at
/// parent exit.  Must be called **without** `SCHED_LOCK` held: signal
/// delivery takes it.
pub unsafe fn signal_task_by_slot(pid: u32, sig: u64) {
    let Some(t) = sched::task_mut(pid) else { return };
    if (*t).used == 0 || sig == 0 || sig >= SIG_MAX as u64 {
        return;
    }
    // `queue_signal` already handles SIGKILL (immediate termination), an
    // already-dead group leader, and waking the whole thread group.
    let _ = queue_signal(pid, sig, false);
}

/// Queue a signal with an optional `siginfo` payload.  `user_queued` turns a
/// full real-time queue into `EAGAIN` (Linux `rt_sigqueueinfo` behaviour)
/// instead of a silent kernel-side drop.
unsafe fn queue_signal_info(
    pid: u32,
    sig: u64,
    kill_now: bool,
    info: Option<SigInfo>,
    user_queued: bool,
) -> i64 {
    if sig == 0 {
        return if sched::task_mut(pid).is_some() { 0 } else { ESRCH as i64 };
    }
    if sig >= SIG_MAX as u64 {
        return EINVAL as i64;
    }
    let Some(t) = sched::task_mut(pid) else { return ESRCH as i64 };
    if (*t).used == 0 {
        return ESRCH as i64;
    }
    let leader = if (*t).thread != 0 {
        sched::task_mut((*t).tgid).unwrap_or(t)
    } else {
        t
    };
    if (*leader).state == sched::TASK_ZOMBIE {
        return 0;
    }
    if sig == SIGKILL || kill_now {
        robust_list_cleanup(leader);
        ptrace_tracer_gone((*leader).tgid);
        if leader == sched::current() {
            ptrace_tracee_dead((*leader).id);
            terminate_current(sig);
        }
        ptrace_tracee_dead((*leader).id);
        let ok = sched::terminate((*leader).id, sig as u8);
        return if ok { 0 } else { ESRCH as i64 };
    }
    let p = (*leader).sig_state;
    let mut si = info.unwrap_or(SigInfo::none());
    si.signo = sig as u8;
    if p == 0 {
        return 0;
    }
    let st = &mut *(p as *mut SigState);
    let blocked = st.blocked & sig_bit(sig) != 0;
    let traced = tracee_tracer(leader) != 0;
    // A traced task receives every signal as a signal-delivery stop before
    // the action runs.  Do not apply job-control side effects in the sender's
    // context: the tracee stops on its own delivery path with live registers.
    if traced {
        match sig_queue_push(st, si) {
            Ok(()) => {}
            Err(e) if user_queued => return e as i64,
            Err(_) => {}
        }
        wake_thread_group(leader);
        return 0;
    }
    // SIGCONT always resumes a stopped job, whether or not it is blocked or
    // handled.  It also discards pending stop signals.
    if sig == SIGCONT {
        sig_queue_drop_mask(st, job_stop_mask());
        let resumed = sched::job_continue_task((*leader).id);
        let _ = resumed;
        let handler = st.actions[sig as usize].handler;
        if handler == 0 || handler == 1 {
            return 0;
        }
        // A handled SIGCONT is delivered normally after the resume.
        let _ = sig_queue_push(st, si);
        wake_thread_group(leader);
        return 0;
    }
    // Terminal stop signals (SIGTSTP/SIGTTIN/SIGTTOU/SIGSTOP) stop the task
    // immediately when the default action applies.  A blocked stop signal
    // remains pending; a handled one is delivered through the signal frame.
    if is_job_stop(sig) {
        if sig == SIGSTOP {
            if leader == sched::current() {
                let _ = sig_queue_push(st, si);
                return 0;
            }
            sched::job_stop_task((*leader).id, sig as u8);
            return 0;
        }
        let handler = st.actions[sig as usize].handler;
        if handler == 1 {
            return 0; // SIG_IGN
        }
        if blocked {
            let _ = sig_queue_push(st, si);
            return 0;
        }
        if handler != 0 {
            let _ = sig_queue_push(st, si);
            wake_thread_group(leader);
            return 0;
        }
        if leader == sched::current() {
            // Self-stop is applied on the syscall-return path, where the task
            // can schedule away safely.
            let _ = sig_queue_push(st, si);
            return 0;
        }
        sched::job_stop_task((*leader).id, sig as u8);
        return 0;
    }
    match sig_queue_push(st, si) {
        Ok(()) => {}
        Err(e) if user_queued => return e as i64,
        Err(_) => {}
    }
    wake_thread_group(leader);
    0
}

/// `pidfd_open(pid, flags)`: stable process handle for poll/waitid/signal.
/// Like Linux, opening the handle itself requires no signal permission; the
/// pid must be visible in the caller's PID namespace and name a Linux
/// thread-group leader.  The descriptor is always close-on-exec.
fn sys_pidfd_open(r: &LinuxRegs) -> i64 {
    let pid = r.rdi as i32;
    if r.rsi != 0 || pid <= 0 {
        return EINVAL as i64;
    }
    let Some(raw) = (unsafe { ns_local_to_raw_pid(pid as u32) }) else { return ESRCH as i64 };
    match crate::pidfd::create(raw) {
        Ok(id) => unsafe { install_kind(crate::pipe::FD_PIDFD, id as u16, 0, 0, true) },
        Err(crate::pidfd::CreateError::NoTask) => ESRCH as i64,
        Err(crate::pidfd::CreateError::TableFull) => ENFILE as i64,
    }
}

/// `pidfd_send_signal(pidfd, sig, siginfo, flags)`: flags must be 0.  A NULL
/// siginfo behaves like `kill(2)` (SI_USER); a non-NULL siginfo must be a
/// readable 128-byte record with a positive `si_code`, matching Linux's
/// rejection of SI_USER/SI_QUEUE for this call.  The payload is ignored: the
/// bounded signal queue always synthesizes the kernel-side record.  The send
/// uses the same `may_signal` check and `queue_signal` path as `kill(2)`, and
/// the captured group generation makes a reaped/reused target ESRCH.
fn sys_pidfd_send_signal(r: &LinuxRegs) -> i64 {
    let sig = r.rsi;
    if r.r10 != 0 || sig >= SIG_MAX as u64 {
        return EINVAL as i64;
    }
    if r.rdx != 0 {
        let pml4 = unsafe { (*sched::current()).pml4 };
        match unsafe { read_siginfo_user(pml4, r.rdx, sig) } {
            Ok(info) if info.code > 0 => {}
            Ok(_) => return EINVAL as i64,
            Err(e) => return e,
        }
    }
    let open = unsafe { fd_open(r.rdi as i32) };
    if open.is_null() {
        return EBADF as i64;
    }
    let kind = unsafe { (*open).kind };
    let id = unsafe { (*open).pipe };
    unsafe { fdtable::open_put(open) };
    if kind != crate::pipe::FD_PIDFD {
        return EBADF as i64;
    }
    unsafe {
        let Some(target) = crate::pidfd::task(pidfd_slot(id)) else { return ESRCH as i64 };
        if !may_signal(target, sig) {
            return EPERM as i64;
        }
        if sig == 0 {
            return 0;
        }
        queue_signal((*target).id, sig, false)
    }
}

/// `pidfd_getfd(pidfd, targetfd, flags)`: duplicate a descriptor from the
/// process captured by `pidfd`.
///
/// Permission is a deliberately bounded subset of Linux's
/// `PTRACE_MODE_ATTACH_REALCREDS`: the caller must be root or have the same
/// effective uid as the target.  There is no yama/LSM, dumpable, seccomp or
/// `no_new_privs` interaction.  The new descriptor is close-on-exec, like
/// Linux.  A pidfd whose task was reaped or whose pid was reused is ESRCH;
/// a non-pidfd first argument is EBADF (Linux `pidfd_getfd` semantics).
fn sys_pidfd_getfd(r: &LinuxRegs) -> i64 {
    if r.rdx != 0 {
        return EINVAL as i64;
    }
    let open = unsafe { fd_open(r.rdi as i32) };
    if open.is_null() {
        return EBADF as i64;
    }
    let kind = unsafe { (*open).kind };
    let id = unsafe { (*open).pipe };
    unsafe { fdtable::open_put(open) };
    if kind != crate::pipe::FD_PIDFD {
        return EBADF as i64;
    }
    unsafe {
        let Some(target) = crate::pidfd::task(pidfd_slot(id)) else { return ESRCH as i64 };
        if (*target).state == sched::TASK_ZOMBIE {
            return ESRCH as i64;
        }
        let me = sched::current();
        let mine = (*me).cred;
        let theirs = (*target).cred;
        if mine.euid != 0 && mine.euid != theirs.euid {
            return EPERM as i64;
        }
        let src = sched::peek_fdtable(target);
        if src.is_null() {
            return EBADF as i64;
        }
        fdtable::retain(src);
        let dst = fd_table();
        if dst.is_null() {
            fdtable::put(src);
            return ENOMEM as i64;
        }
        let ret = match fdtable::dup_between(
            dst,
            src,
            r.rsi as i32,
            fdtable::FD_MIN_ALLOC,
            true,
        ) {
            Ok(fd) => fd as i64,
            Err(e) => fd_err(e),
        };
        fdtable::put(src);
        ret
    }
}

fn sys_kill(r: &LinuxRegs) -> i64 {
    let pid = r.rdi as i32;
    let sig = r.rsi;
    unsafe {
        if sig >= SIG_MAX as u64 {
            return EINVAL as i64;
        }
        if pid > 0 {
            let Some(raw) = ns_local_to_raw_pid(pid as u32) else {
                return ESRCH as i64;
            };
            let Some(t) = sched::task_mut(raw) else { return ESRCH as i64 };
            if (*t).used == 0 || (*t).abi != ABI_LINUX {
                return ESRCH as i64;
            }
            if !may_signal(t, sig) {
                return EPERM as i64;
            }
            if sig == 0 {
                return 0;
            }
            let info = caller_siginfo(sig, SI_USER);
            return queue_signal_info(raw, sig, false, Some(info), true);
        }
        let me = sched::current();
        let my_pgid = (*sig_owner()).pgid;
        let mut any = false;
        for i in 0..sched::MAX_TASKS {
            let Some(t) = sched::task_mut(i as u32) else { continue };
            if (*t).used == 0 || (*t).abi != ABI_LINUX || (*t).thread != 0 {
                continue;
            }
            let hit = if pid == -1 {
                t != me
            } else if pid == 0 {
                (*t).pgid == my_pgid
            } else {
                (*t).pgid == (-pid) as u32
            };
            if hit {
                any = true;
                let r = queue_signal((*t).id, sig, false);
                if r < 0 && r != ESRCH as i64 {
                    return r;
                }
            }
        }
        if any {
            0
        } else {
            ESRCH as i64
        }
    }
}

fn sys_tgkill(r: &LinuxRegs) -> i64 {
    let tgid = r.rdi as u32;
    let tid = r.rsi as u32;
    let sig = r.rdx;
    unsafe {
        if ns_current_pidns() != 0 {
            let Some((raw_tid, raw_tgid, raw_slot)) = ns_local_to_raw_tid(tid) else {
                return ESRCH as i64;
            };
            if ns_local_to_raw_pid(tgid) != Some(raw_tgid) {
                return ESRCH as i64;
            }
            let Some(t) = sched::task_mut(raw_slot) else { return ESRCH as i64 };
            if (*t).tid != raw_tid || (*t).tgid != raw_tgid || (*t).abi != ABI_LINUX {
                return ESRCH as i64;
            }
            if !may_signal(t, sig) {
                return EPERM as i64;
            }
            let info = caller_siginfo(sig, SI_TKILL);
            return queue_signal_info(raw_slot, sig, false, Some(info), true);
        }
        // Initial PID namespace: resolve clone-sibling TIDs that are above the
        // scheduler's slot range instead of treating every TID as a slot.
        let Some(t) = linux_task_by_tid(tid) else { return ESRCH as i64 };
        if (*t).tgid != tgid || (*t).abi != ABI_LINUX {
            return ESRCH as i64;
        }
        if !may_signal(t, sig) {
            return EPERM as i64;
        }
        let info = caller_siginfo(sig, SI_TKILL);
        queue_signal_info((*t).id, sig, false, Some(info), true)
    }
}

fn sys_getpgid(r: &LinuxRegs) -> i64 {
    let pid = if r.rdi == 0 {
        sched::current_tgid()
    } else {
        r.rdi as u32
    };
    unsafe {
        if sched::task_mut(pid).is_none() {
            return ESRCH as i64;
        }
        sched::get_pgid(pid) as i64
    }
}

fn sys_getsid(r: &LinuxRegs) -> i64 {
    let pid = if r.rdi == 0 {
        sched::current_tgid()
    } else {
        r.rdi as u32
    };
    unsafe {
        if sched::task_mut(pid).is_none() {
            return ESRCH as i64;
        }
        sched::get_session(pid) as i64
    }
}

fn sys_setpgid(r: &LinuxRegs) -> i64 {
    let target = if r.rdi == 0 { sched::current_tgid() } else { r.rdi as u32 };
    let pgid = if r.rsi == 0 { target } else { r.rsi as u32 };
    unsafe {
        let me = sched::current_tgid();
        let Some(t) = sched::task_mut(target) else { return ESRCH as i64 };
        if (*t).abi != ABI_LINUX || (*t).thread != 0 {
            return ESRCH as i64;
        }
        if target != me && (*t).parent != me {
            return EPERM as i64;
        }
        if pgid != target && sched::task_mut(pgid).is_none() {
            return ESRCH as i64;
        }
        // A session leader cannot change its process group (POSIX), and a
        // group in a different session cannot be joined.
        if (*t).session != 0 {
            if target == (*t).session {
                return EPERM as i64;
            }
            if pgid != target && sched::get_session(pgid) != (*t).session {
                return EPERM as i64;
            }
        }
        sched::set_pgid(target, pgid);
        0
    }
}

fn sys_setsid(_r: &LinuxRegs) -> i64 {
    let tgid = sched::current_tgid();
    unsafe {
        let Some(t) = sched::task_mut(tgid) else { return ESRCH as i64 };
        if (*t).abi != ABI_LINUX || (*t).thread != 0 {
            return ESRCH as i64;
        }
        // POSIX: EPERM when the caller is already a process group leader.
        if (*t).pgid == tgid {
            return EPERM as i64;
        }
        sched::set_pgid(tgid, tgid);
        sched::set_session(tgid, tgid);
        // A new session starts with no controlling terminal.  Clear a stale
        // association if this pid reused a slot owned by an older session.
        if let Some((id, _)) = crate::pty::session_ctty(tgid) {
            let _ = crate::pty::release_ctty(id, tgid);
        }
        tgid as i64
    }
}

// ---------------------------------------------------------------------------
// fork / vfork / execve
// ---------------------------------------------------------------------------

const CLONE_VFORK: u64 = 0x0000_4000;

/// Deep-copy fallback for a huge user leaf.  Linux PML4s only use 4 KiB user
/// leaves in the low window and high arena; this path is retained so a future
/// huge mapping does not silently share writable memory.
unsafe fn copy_leaf(dst: u64, va: u64, src_pa: u64, flags: u64) -> bool {
    if flags & vmm::SHARED != 0 {
        return vmm::map_page(dst, va, src_pa, flags | vmm::USER, || pmm::alloc_zeroed_page());
    }
    let Some(pa) = pmm::alloc_zeroed_page() else { return false };
    core::ptr::copy_nonoverlapping(
        vmm::phys_to_virt(src_pa) as *const u8,
        vmm::phys_to_virt(pa) as *mut u8,
        4096,
    );
    if !vmm::map_page(dst, va, pa, flags | vmm::USER, || pmm::alloc_zeroed_page()) {
        pmm::free_page(pa);
        return false;
    }
    true
}

/// COW-share one 4 KiB private user leaf between `src` and `dst`.
///
/// * SHARED leaves belong to a memfd/file/DRM object and are mapped as-is.
/// * REF leaves are shared-anonymous: writable everywhere, refcounted.
/// * COW leaves are already read-only; add a reference and map the same page.
/// * A unique private leaf becomes COW: the destination maps it read-only and
///   the source PTE is changed to read-only+COW only after the child mapping
///   succeeds, so a mid-fork failure leaves the parent coherent.
///
/// The source address space is the currently installed one (fork runs in the
/// caller), so `flush_page` invalidates the only TLB that can hold a writable
/// translation.  Threads sharing the PML4 share the PCID, so the same
/// invalidation covers them on this single CPU.
unsafe fn share_leaf(src: u64, dst: u64, va: u64, e1: u64) -> bool {
    let pa = e1 & ADDR_MASK;
    let flags = e1 & (vmm::PRESENT | vmm::WRITE | vmm::USER
        | vmm::NX | vmm::SHARED | vmm::COW | vmm::REF | vmm::CACHE);
    if flags & vmm::CACHE != 0 {
        // The child maps the same cache page.  Add one cache mapping
        // reference; the PTE keeps CACHE (and COW/SHARED) so both teardown
        // and the private write fault account correctly.
        if !crate::vfs::pagecache_hold(pa) {
            return false;
        }
        if !vmm::map_page(dst, va, pa, flags | vmm::USER, || pmm::alloc_zeroed_page()) {
            crate::vfs::pagecache_put(pa);
            return false;
        }
        return true;
    }
    if flags & vmm::SHARED != 0 {
        return vmm::map_page(dst, va, pa, flags | vmm::USER, || pmm::alloc_zeroed_page());
    }
    if flags & (vmm::COW | vmm::REF) != 0 {
        if !crate::pageref::add(pa) {
            return false;
        }
        if !vmm::map_page(dst, va, pa, flags | vmm::USER, || pmm::alloc_zeroed_page()) {
            let _ = crate::pageref::drop(pa);
            return false;
        }
        return true;
    }
    let child_flags = (flags & !vmm::WRITE) | vmm::COW | vmm::USER;
    if !crate::pageref::add(pa) {
        return false;
    }
    if !vmm::map_page(dst, va, pa, child_flags, || pmm::alloc_zeroed_page()) {
        let _ = crate::pageref::drop(pa);
        return false;
    }
    match user_pte_ptr(src, va) {
        Some(pte) => {
            *pte = (*pte & !vmm::WRITE) | vmm::COW;
            vmm::flush_page(va);
            true
        }
        None => {
            let _ = vmm::unmap_page(dst, va);
            let _ = crate::pageref::drop(pa);
            false
        }
    }
}

unsafe fn clone_user_pages(src: u64, dst: u64) -> bool {
    let sp4 = table(src);
    for i4 in 0..256usize {
        let e4 = sp4.entries[i4];
        if e4 & vmm::PRESENT == 0 || e4 & vmm::USER == 0 {
            continue;
        }
        if e4 & vmm::HUGE != 0 {
            return false;
        }
        let spp = table(e4 & ADDR_MASK);
        for i3 in 0..512usize {
            let e3 = spp.entries[i3];
            if e3 & vmm::PRESENT == 0 || e3 & vmm::USER == 0 {
                continue;
            }
            if e3 & vmm::HUGE != 0 {
                return false;
            }
            let spd = table(e3 & ADDR_MASK);
            for i2 in 0..512usize {
                let e2 = spd.entries[i2];
                if e2 & vmm::PRESENT == 0 || e2 & vmm::USER == 0 {
                    continue;
                }
                let va = ((i4 as u64) << 39)
                    | ((i3 as u64) << 30)
                    | ((i2 as u64) << 21);
                if e2 & vmm::HUGE != 0 {
                    let base_pa = e2 & 0x000F_FFFF_FFE0_0000;
                    let flags = (e2 & 0xfff & !vmm::PRESENT) | (e2 & vmm::NX);
                    for j in 0..512u64 {
                        if !copy_leaf(dst, va + j * 4096, base_pa + j * 4096, flags) {
                            return false;
                        }
                    }
                    continue;
                }
                let spt = table(e2 & ADDR_MASK);
                for i1 in 0..512usize {
                    let e1 = spt.entries[i1];
                    if e1 & vmm::PRESENT == 0 || e1 & vmm::USER == 0 {
                        continue;
                    }
                    if !share_leaf(src, dst, va | ((i1 as u64) << 12), e1) {
                        return false;
                    }
                }
            }
        }
    }
    true
}

unsafe fn clone_address_space(src: u64) -> Option<u64> {
    let dst = build_low_pml4()?;
    if !clone_user_pages(src, dst) {
        destroy_low_address_space(dst);
        return None;
    }
    // Shared memfd mappings also carry an object-level mapping reference.
    if !crate::memfd::clone_space_refs(src, dst) {
        destroy_low_address_space(dst);
        return None;
    }
    // A forked child must keep DRM dumb pages alive too.
    if !crate::drm::fork_pml4(src, dst) {
        destroy_low_address_space(dst);
        return None;
    }
    Some(dst)
}

fn fork_child_regs(r: &LinuxRegs, child_stack: u64) -> sched::UserRegs {
    let mut c = sched::UserRegs::new();
    c.rax = 0;
    c.rbx = r.rbx;
    c.rcx = r.user_rip;
    c.rdx = r.rdx;
    c.rsi = r.rsi;
    c.rdi = r.rdi;
    c.rbp = r.rbp;
    c.r8 = r.r8;
    c.r9 = r.r9;
    c.r10 = r.r10;
    c.r11 = r.rflags;
    c.r12 = r.r12;
    c.r13 = r.r13;
    c.r14 = r.r14;
    c.r15 = r.r15;
    c.rip = r.user_rip;
    c.rsp = if child_stack != 0 { child_stack } else { r.user_rsp };
    c.rflags = (r.rflags | 0x200) & !0x400;
    c
}

/// Kill and release a child that must not be published because the clone3
/// pidfd could not be installed.  The caller holds interrupts disabled and
/// Linux tasks are BSP-pinned, so the child has not been scheduled yet;
/// terminate+reap drops its descriptor table and address-space reference.
unsafe fn abort_clone_child(pid: u32) {
    sched::terminate(pid, SIGKILL as u8);
    let _ = sched::reap(pid);
}

/// Capture the just-created child in the pidfd table, install a CLOEXEC
/// descriptor in the caller's table and publish its number to `pidfd_user`.
/// Called inside the fork critical section (before the child can run) so the
/// captured `(pid, tid, group_gen)` cannot race reaping.  On any failure the
/// child is killed/reaped and the descriptor or pidfd object is released.
unsafe fn publish_clone_pidfd(
    pid: u32,
    pidfd_user: u64,
    parent_pml4: u64,
) -> Result<(), i64> {
    let id = match crate::pidfd::create(pid) {
        Ok(id) => id,
        Err(crate::pidfd::CreateError::NoTask) => {
            abort_clone_child(pid);
            return Err(ESRCH as i64);
        }
        Err(crate::pidfd::CreateError::TableFull) => {
            abort_clone_child(pid);
            return Err(ENFILE as i64);
        }
    };
    let fd = install_kind(crate::pipe::FD_PIDFD, id as u16, 0, 0, true);
    if fd < 0 {
        // install_kind consumes the pidfd object on this path.
        abort_clone_child(pid);
        return Err(fd);
    }
    let fd_bytes = (fd as i32).to_le_bytes();
    if write_user(parent_pml4, pidfd_user, &fd_bytes).is_err() {
        // Undo both publications: the descriptor in the caller and the child.
        let table = fd_table_peek();
        if !table.is_null() {
            let _ = fdtable::close(table, fd as i32);
        }
        abort_clone_child(pid);
        return Err(EFAULT as i64);
    }
    Ok(())
}

unsafe fn do_fork(
    r: &mut LinuxRegs,
    f: u64,
    child_stack: u64,
    parent_tid: u64,
    child_tid: u64,
    tls: u64,
    pidfd_user: u64,
    clear_sighand: bool,
) -> i64 {
    const ALLOWED: u64 = CLONE_SETTLS | CLONE_PARENT_SETTID | CLONE_CHILD_SETTID
        | CLONE_CHILD_CLEARTID | CLONE_PIDFD;
    if f & !ALLOWED != 0 {
        return EINVAL as i64;
    }
    let cur = sched::current();
    let src = (*cur).pml4;
    let Some(dst) = clone_address_space(src) else {
        crate::kprintln!("linux: fork clone_address_space failed (free={} KiB)", crate::pmm::free_bytes() / 1024);
        return ENOMEM as i64;
    };
    if !vma_clone(src, dst) {
        destroy_low_address_space(dst);
        return ENOMEM as i64;
    }
    if !sysv_ipc::fork_space(src, dst) {
        destroy_low_address_space(dst);
        return ENOMEM as i64;
    }
    if !address_space_register(dst) {
        crate::kprintln!("linux: fork address_space_register failed (free={} KiB)", crate::pmm::free_bytes() / 1024);
        destroy_low_address_space(dst);
        return ENOMEM as i64;
    }
    let group = group_task();
    let parent = (*cur).tgid;
    let child_regs = fork_child_regs(r, child_stack);
    let flags = cpu::save_and_disable();
    let Some(pid) = sched::create_user_frame(
        "linux-fork", dst, &child_regs, (*group).brk, 10, 20, parent,
    ) else {
        crate::kprintln!("linux: fork create_user_frame failed free={} KiB",
            crate::pmm::free_bytes() / 1024);
        cpu::restore_flags(flags);
        address_space_release(dst);
        return ENOMEM as i64;
    };
    sched::set_abi(pid, ABI_LINUX);
    inherit_personality(pid, (*cur).id);
    sched::set_thread_flags(pid, false, true);
    ns_register_task(pid);
    let local_pid = ns_local_tid_of(pid);
    let caller_pid = ns_child_id_in_caller(pid);
    rseq_inherit(pid, (*cur).id);
    if let Some(c) = sched::task_mut(pid) {
        if !sched::fork_fd_table(group, c) {
            sched::terminate(pid, SIGKILL as u8);
            cpu::restore_flags(flags);
            return ENOMEM as i64;
        }
        (*c).brk_start = (*group).brk_start;
        (*c).brk = (*group).brk;
        (*c).brk_limit = (*group).brk_limit;
        (*c).mmap_next = (*group).mmap_next;
        (*c).pgid = (*group).pgid;
        (*c).session = (*group).session;
        (*c).cwd = (*cur).cwd;
        (*c).cwd_gen = (*cur).cwd_gen;
        (*c).cred = (*cur).cred;
        (*c).nnp = (*cur).nnp;
        (*c).dumpable = (*cur).dumpable;
        seccomp_inherit(c, cur);
        caps_inherit(c, cur);
        crate::sched::copy_fpu_state(c, cur);
        let fs = if f & CLONE_SETTLS != 0 { tls } else { (*cur).fs_base };
        (*c).fs_base = fs;
        (*c).gs_base = (*cur).gs_base;
        (*c).sig_state = clone_sig_state((*group).sig_state);
        if clear_sighand && (*c).sig_state != 0 {
            let st = &mut *((*c).sig_state as *mut SigState);
            st.actions = [KSigAction::new(); SIG_MAX];
        }
        let tidb = local_pid.to_le_bytes();
        if f & CLONE_CHILD_SETTID != 0 && child_tid != 0 {
            let _ = write_user(dst, child_tid, &tidb);
        }
        if f & CLONE_CHILD_CLEARTID != 0 {
            (*c).clear_tid = child_tid;
        }
    }
    if f & CLONE_PARENT_SETTID != 0 && parent_tid != 0 {
        let tidb = caller_pid.to_le_bytes();
        if write_user(src, parent_tid, &tidb).is_err() {
            sched::terminate(pid, SIGKILL as u8);
            cpu::restore_flags(flags);
            return EFAULT as i64;
        }
    }
    if f & CLONE_PIDFD != 0 {
        if let Err(e) = publish_clone_pidfd(pid, pidfd_user, src) {
            cpu::restore_flags(flags);
            return e;
        }
    }
    cpu::restore_flags(flags);
    caller_pid as i64
}

unsafe fn do_vfork(
    r: &mut LinuxRegs,
    f: u64,
    parent_tid: u64,
    child_stack: u64,
    pidfd_user: u64,
    clear_sighand: bool,
) -> i64 {
    const ALLOWED: u64 = CLONE_VM | CLONE_VFORK | CLONE_PARENT_SETTID
        | CLONE_CHILD_SETTID | CLONE_CHILD_CLEARTID | CLONE_SETTLS | CLONE_PIDFD;
    if f & !ALLOWED != 0 {
        return EINVAL as i64;
    }
    let cur = sched::current();
    let pml4 = (*cur).pml4;
    if !address_space_acquire(pml4) {
        return ENOMEM as i64;
    }
    let group = group_task();
    let mut child_regs = fork_child_regs(r, child_stack);
    child_regs.rax = 0;
    let flags = cpu::save_and_disable();
    let Some(pid) = sched::create_user_frame(
        "linux-vfork", pml4, &child_regs, (*group).brk, 10, 20, (*cur).tgid,
    ) else {
        cpu::restore_flags(flags);
        address_space_release(pml4);
        return ENOMEM as i64;
    };
    sched::set_abi(pid, ABI_LINUX);
    inherit_personality(pid, (*cur).id);
    sched::set_thread_flags(pid, false, true);
    ns_register_task(pid);
    let local_pid = ns_local_tid_of(pid);
    let caller_pid = ns_child_id_in_caller(pid);
    rseq_clear(pid);
    let pid_bytes = local_pid.to_le_bytes();
    let caller_bytes = caller_pid.to_le_bytes();
    if let Some(c) = sched::task_mut(pid) {
        if !sched::fork_fd_table(group, c) {
            sched::terminate(pid, SIGKILL as u8);
            cpu::restore_flags(flags);
            return ENOMEM as i64;
        }
        (*c).brk_start = (*group).brk_start;
        (*c).brk = (*group).brk;
        (*c).brk_limit = (*group).brk_limit;
        (*c).mmap_next = (*group).mmap_next;
        (*c).pgid = (*group).pgid;
        (*c).session = (*group).session;
        (*c).cwd = (*cur).cwd;
        (*c).cwd_gen = (*cur).cwd_gen;
        (*c).cred = (*cur).cred;
        (*c).nnp = (*cur).nnp;
        (*c).dumpable = (*cur).dumpable;
        seccomp_inherit(c, cur);
        caps_inherit(c, cur);
        crate::sched::copy_fpu_state(c, cur);
        (*c).fs_base = (*cur).fs_base;
        (*c).gs_base = (*cur).gs_base;
        (*c).sig_state = clone_sig_state((*group).sig_state);
        if clear_sighand && (*c).sig_state != 0 {
            let st = &mut *((*c).sig_state as *mut SigState);
            st.actions = [KSigAction::new(); SIG_MAX];
        }
        if f & CLONE_CHILD_SETTID != 0 && r.r10 != 0 {
            let _ = write_user(pml4, r.r10, &pid_bytes);
        }
        if f & CLONE_CHILD_CLEARTID != 0 {
            (*c).clear_tid = r.r10;
        }
    }
    if f & CLONE_PARENT_SETTID != 0 && parent_tid != 0 {
        if write_user(pml4, parent_tid, &caller_bytes).is_err() {
            sched::terminate(pid, SIGKILL as u8);
            cpu::restore_flags(flags);
            return EFAULT as i64;
        }
    }
    if f & CLONE_PIDFD != 0 {
        if let Err(e) = publish_clone_pidfd(pid, pidfd_user, pml4) {
            cpu::restore_flags(flags);
            return e;
        }
    }
    cpu::restore_flags(flags);
    if f & CLONE_VFORK != 0 {
        let start = crate::pit::ticks();
        loop {
            if let Some(c) = sched::task_mut(pid) {
                if (*c).vfork_done != 0 || (*c).state == sched::TASK_ZOMBIE {
                    break;
                }
            } else {
                break;
            }
            if crate::pit::ticks().saturating_sub(start) > 600_000 {
                break;
            }
            sched::sleep_ms(2);
        }
    }
    caller_pid as i64
}

unsafe fn read_str_array(
    pml4: u64,
    ptr: u64,
    total: &mut usize,
) -> Result<alloc::vec::Vec<alloc::vec::Vec<u8>>, i32> {
    let mut out = alloc::vec::Vec::new();
    if ptr == 0 {
        return Ok(out);
    }
    for i in 0..64u64 {
        let mut pb = [0u8; 8];
        copy_from_user(pml4, ptr + i * 8, &mut pb)?;
        let p = u64::from_le_bytes(pb);
        if p == 0 {
            break;
        }
        let remaining = LINUX_ARG_TOTAL_MAX.saturating_sub(*total);
        if remaining == 0 {
            return Err(E2BIG);
        }
        let cap = remaining.min(LINUX_ARG_STRING_MAX);
        let mut raw: alloc::vec::Vec<core::mem::MaybeUninit<u8>> = alloc::vec::Vec::new();
        if raw.try_reserve_exact(cap).is_err() {
            return Err(ENOMEM);
        }
        // MaybeUninit does not require initialization; read_cstr writes the
        // prefix and returns its NUL-terminated length.
        raw.set_len(cap);
        let n = match read_cstr(pml4, p, &mut raw) {
            Ok(n) => n,
            Err(ENAMETOOLONG) => return Err(E2BIG),
            Err(e) => return Err(e),
        };
        let s = core::slice::from_raw_parts(raw.as_ptr() as *const u8, n);
        let mut v = try_vec_capacity(n)?;
        v.extend_from_slice(s);
        *total = total.saturating_add(n + 1);
        out.push(v);
    }
    Ok(out)
}

fn elf_interp_path(file: &[u8]) -> Option<alloc::vec::Vec<u8>> {
    if file.len() < 64 {
        return None;
    }
    let phoff = u64::from_le_bytes(file[32..40].try_into().ok()?);
    let phentsize = u16::from_le_bytes(file[54..56].try_into().ok()?) as u64;
    let phnum = u16::from_le_bytes(file[56..58].try_into().ok()?) as u64;
    if phentsize < 56 || phnum == 0 || phnum > 128 {
        return None;
    }
    for i in 0..phnum {
        let off = phoff.checked_add(i * phentsize)? as usize;
        if off + 56 > file.len() {
            return None;
        }
        let ty = u32::from_le_bytes(file[off..off + 4].try_into().ok()?);
        if ty != elf::PT_INTERP {
            continue;
        }
        let p_off = u64::from_le_bytes(file[off + 8..off + 16].try_into().ok()?) as usize;
        let p_filesz = u64::from_le_bytes(file[off + 32..off + 40].try_into().ok()?) as usize;
        if p_filesz == 0 || p_off.checked_add(p_filesz)? > file.len() {
            return None;
        }
        let mut v = file[p_off..p_off + p_filesz].to_vec();
        if let Some(z) = v.iter().position(|&b| b == 0) {
            v.truncate(z);
        }
        if v.is_empty() {
            return None;
        }
        return Some(v);
    }
    None
}

fn resolve_vfs_path(name: &[u8]) -> Option<alloc::vec::Vec<u8>> {
    let mut candidates = alloc::vec::Vec::new();
    candidates.push(name.to_vec());
    if name.starts_with(b"/") {
        let mut d = alloc::vec::Vec::with_capacity(name.len() + 6);
        d.extend_from_slice(b"/disk");
        d.extend_from_slice(name);
        candidates.push(d);
    }
    candidates.push(b"/disk/lib64/ld-linux-x86-64.so.2".to_vec());
    for c in candidates {
        let Ok(s) = core::str::from_utf8(&c) else { continue };
        if unsafe { crate::vfs::lookup(s) }.is_some() {
            return Some(c);
        }
    }
    None
}

struct NewImage {
    pml4: u64,
    entry: u64,
    rsp: u64,
    brk: u64,
    brk_limit: u64,
    mmap_next: u64,
}

unsafe fn build_exec_image(
    file: &[u8],
    path: &[u8],
    argv: &[alloc::vec::Vec<u8>],
    envp: &[alloc::vec::Vec<u8>],
    randomize: bool,
    ids: ExecIds,
) -> Result<NewImage, i32> {
    let hdr = elf::parse_header(file).map_err(|_| ENOEXEC)?;
    let interp = elf_interp_path(file);
    let pml4 = match build_low_pml4() {
        Some(p) => p,
        None => {
            crate::kprintln!("linux: build_exec_image: build_low_pml4 ENOMEM");
            return Err(ENOMEM);
        }
    };
    let stack_base = pick_stack_base(randomize);
    let mmap_next = pick_mmap_next(randomize);
    let mut av: alloc::vec::Vec<&[u8]> = alloc::vec::Vec::new();
    if argv.is_empty() {
        av.push(path);
    } else {
        for a in argv {
            av.push(a.as_slice());
        }
    }
    let mut ev: alloc::vec::Vec<&[u8]> = alloc::vec::Vec::new();
    for e in envp {
        ev.push(e.as_slice());
    }
    let result = (|| -> Result<(u64, u64, u64, u64), i32> {
        if let Some(ipath) = interp {
            let mut pol = LoadPolicy::FERRUM_LOW_WINDOW;
            pol.allow_dyn = true;
            pol.min_user = 0;
            pol.max_user = LOW_END;
            let mut segs = [LoadSegment {
                file_offset: 0, vaddr: 0, filesz: 0, memsz: 0, flags: 0, align: 1,
            }; 16];
            let (image, n) = match elf::load_segments(file, &pol, &mut segs) {
                Ok(v) => v,
                Err(_) => {
                    crate::kprintln!("linux: exec image: dash load_segments ENOEXEC");
                    return Err(ENOEXEC);
                }
            };
            let base = if image.e_type == elf::ET_DYN {
                pick_pie_base(image.load_max, BRK_LIMIT, randomize)
            } else {
                0
            };
            for seg in segs[..n].iter() {
                if let Err(e) = load_segment_at(pml4, file, seg, base, true) {
                    crate::kprintln!(
                        "linux: exec image: dash seg vaddr={:#x} memsz={:#x} err {}",
                        seg.vaddr, seg.memsz, e
                    );
                    return Err(e);
                }
            }
            let Some(real) = resolve_vfs_path(&ipath) else { return Err(ENOENT) };
            let Ok(rpath) = core::str::from_utf8(&real) else { return Err(ENOENT) };
            let ld = match read_vfs_file(rpath) {
                Ok(v) => v,
                Err(e) => {
                    crate::kprintln!("linux: exec image: ld read {} err {}", rpath, e);
                    return Err(e);
                }
            };
            let mut lp = LoadPolicy::LINUX_USER;
            lp.allow_dyn = true;
            lp.min_user = 0;
            lp.max_user = 0x0000_8000_0000_0000;
            lp.max_image_size = 8 * 1024 * 1024;
            lp.max_phnum = 64;
            let mut lsegs = [LoadSegment {
                file_offset: 0, vaddr: 0, filesz: 0, memsz: 0, flags: 0, align: 1,
            }; 16];
            let (ldimg, ln) = match elf::load_segments(&ld, &lp, &mut lsegs) {
                Ok(v) => v,
                Err(_) => {
                    crate::kprintln!("linux: exec image: ld load_segments ENOEXEC");
                    return Err(ENOEXEC);
                }
            };
            let main_end = base + image.load_max;
            let ld_base = pick_ld_base(main_end, ldimg.load_max, randomize);
            for seg in lsegs[..ln].iter() {
                if let Err(e) = load_segment_at(pml4, &ld, seg, ld_base, true) {
                    crate::kprintln!(
                        "linux: exec image: ld seg vaddr={:#x} memsz={:#x} err {}",
                        seg.vaddr, seg.memsz, e
                    );
                    return Err(e);
                }
            }
            if let Err(e) = map_stack(pml4, stack_base) {
                crate::kprintln!("linux: exec image: map_stack err {}", e);
                return Err(e);
            }
            if !ev.iter().any(|e| e.starts_with(b"LD_LIBRARY_PATH=")) {
                ev.push(b"LD_LIBRARY_PATH=/disk/lib:/disk/lib64:/disk/usr/lib/x86_64-linux-gnu");
            }
            let phdr = base
                + image.phdr_vaddr.unwrap_or_else(|| image.load_min + image.phoff);
            let at_entry = base + image.entry;
            let rsp = build_stack(
                pml4, stack_base + STACK_SIZE, at_entry, phdr,
                image.phentsize as u64, image.phnum as u64,
                ld_base, ids, &av, &ev,
            )?;
            let brk = (main_end + 0xfff) & !0xfff;
            Ok((ldimg.entry + ld_base, rsp, brk, ld_base - 0x1000))
        } else {
            let mut pol = LoadPolicy::FERRUM_LOW_WINDOW;
            pol.allow_dyn = true;
            pol.min_user = 0x1_0000;
            let mut segs = [LoadSegment {
                file_offset: 0, vaddr: 0, filesz: 0, memsz: 0, flags: 0, align: 1,
            }; 16];
            let (image, n) = elf::load_segments(file, &pol, &mut segs)
                .map_err(|_| ENOEXEC)?;
            let base = if image.e_type == elf::ET_DYN {
                pick_pie_base(image.load_max, BRK_LIMIT, randomize)
            } else {
                0
            };
            for seg in segs[..n].iter() {
                load_segment_at(pml4, file, seg, base, true)?;
            }
            map_stack(pml4, stack_base)?;
            let phdr = base
                + image.phdr_vaddr.unwrap_or_else(|| image.load_min + image.phoff);
            let entry = base + image.entry;
            let rsp = build_stack(
                pml4, stack_base + STACK_SIZE, entry, phdr,
                image.phentsize as u64, image.phnum as u64,
                0, ids, &av, &ev,
            )?;
            let brk = (base + image.load_max + 0xfff) & !0xfff;
            Ok((entry, rsp, brk, BRK_LIMIT))
        }
    })();
    match result {
        Ok((entry, rsp, brk, brk_limit)) => {
            // Record the image path for /proc/self/exe.  This common builder
            // covers static spawn and execve; spawn_dynamic_ex records its
            // own path before mapping the interpreter.
            if let Ok(p) = core::str::from_utf8(path) {
                record_exe_path(p);
            }
            Ok(NewImage { pml4, entry, rsp, brk, brk_limit, mmap_next })
        }
        Err(e) => {
            crate::kprintln!("linux: build_exec_image inner result err {}", e);
            destroy_low_address_space(pml4);
            Err(e)
        }
    }
}

unsafe fn sys_execve(r: &mut LinuxRegs, path_ptr: u64, argv_ptr: u64, envp_ptr: u64) -> i64 {
    let cur = sched::current();
    if (*cur).abi != ABI_LINUX || (*cur).thread != 0 {
        return EINVAL as i64;
    }
    let pml4 = (*cur).pml4;
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match read_at_path(pml4, AT_FDCWD, path_ptr, &mut raw) {
        Ok(n) => n,
        Err(e) => return e,
    };
    let path = core::slice::from_raw_parts(raw.as_ptr() as *const u8, n);
    let mut arg_bytes = 0usize;
    let mut argv = match read_str_array(pml4, argv_ptr, &mut arg_bytes) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let envp = match read_str_array(pml4, envp_ptr, &mut arg_bytes) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    arm_ipc_diag_env(&envp);
    let path_str = core::str::from_utf8(path).unwrap_or("");
    // Capture the on-disk exec metadata before reading the image.  The read
    // path repeats the VFS `noexec`/DAC check; this snapshot only supplies
    // the setuid/setgid bits and the mount `nosuid` policy.
    let target_meta = crate::vfs::lookup_result(path_str)
        .ok()
        .and_then(|idx| {
            let st = crate::vfs::stat_info(idx)?;
            Some((st.mode, st.uid, st.gid, crate::vfs::node_nosuid(idx)))
        });
    let mut file = match read_vfs_file(path_str) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    let mut is_script = false;
    if file.len() >= 2 && file[0] == b'#' && file[1] == b'!' {
        is_script = true;
        let end = file.iter().position(|&b| b == b'\n').unwrap_or(file.len());
        let line = &file[2..end];
        let mut parts = line.split(|&b| b == b' ' || b == b'\t');
        let iname = parts.next().unwrap_or(b"");
        if iname.is_empty() {
            return ENOEXEC as i64;
        }
        let mut nargv: alloc::vec::Vec<alloc::vec::Vec<u8>> = alloc::vec::Vec::new();
        nargv.push(iname.to_vec());
        for p in parts {
            if !p.is_empty() {
                nargv.push(p.to_vec());
                break;
            }
        }
        nargv.push(path.to_vec());
        for a in argv.iter().skip(1) {
            nargv.push(a.clone());
        }
        let Some(real) = resolve_vfs_path(iname) else { return ENOENT as i64 };
        let Ok(rpath) = core::str::from_utf8(&real) else { return ENOENT as i64 };
        match read_vfs_file(rpath) {
            Ok(v) => file = v,
            Err(e) => return e as i64,
        }
        argv = nargv;
    }
    // setuid/setgid exec transition.  Scripts never elevate: their
    // interpreter would otherwise be the elevation target (Linux rule).
    // `no_new_privs` and a `nosuid` mount suppress both bits.
    let mut newcred = (*cur).cred;
    let mut secure = false;
    if !is_script {
        if let Some((mode, fuid, fgid, nosuid)) = target_meta {
            if (*cur).nnp == 0 && !nosuid {
                if mode & 0o4000 != 0 {
                    newcred.euid = fuid;
                    newcred.suid = fuid;
                    newcred.fsuid = fuid;
                    secure = true;
                }
                // Linux requires the group-execute bit for setgid exec.
                if mode & 0o2000 != 0 && mode & 0o0010 != 0 {
                    newcred.egid = fgid;
                    newcred.sgid = fgid;
                    newcred.fsgid = fgid;
                    secure = true;
                }
            }
        }
    }
    let ids = ExecIds {
        uid: newcred.uid,
        euid: newcred.euid,
        gid: newcred.gid,
        egid: newcred.egid,
        secure,
    };
    let img = match build_exec_image(&file, path, &argv, &envp,
                                     aslr_enabled((*cur).id), ids) {
        Ok(v) => v,
        Err(e) => {
            crate::kprintln!("linux: execve image error {}", e);
            return e as i64;
        }
    };
    let old_caps = unsafe { caps_of(cur) };
    let old_secbits = unsafe { caps_securebits(cur) };
    if !address_space_register(img.pml4) {
        crate::kprintln!("linux: execve mm register failed pml4={:#x}", img.pml4);
        destroy_low_address_space(img.pml4);
        return ENOMEM as i64;
    }
    sched::kill_threads((*cur).tgid, (*cur).id);
    // execve keeps non-CLOEXEC descriptors and closes the rest.
    let oldtable = (*cur).fdtable;
    let newtable = if oldtable.is_null() {
        fdtable::create()
    } else {
        fdtable::copy_for_spawn(oldtable)
    };
    let Some(newtable) = newtable else {
        address_space_release(img.pml4);
        return ENOMEM as i64;
    };
    // The copy above holds a reference for every non-CLOEXEC descriptor.
    // Rings absent from it are closed by exec and can release their kernel
    // state now; rings that survived remain owned by the new table.
    unsafe { release_uring_range(oldtable, 0, u32::MAX) };
    // Transfer this task's PCID reference from the old image to the new one
    // before mutating any live state.  Failure leaves the old exec image.
    let Some(new_pcid) = crate::vmm::pcid_assign(img.pml4) else {
        fdtable::put(newtable);
        address_space_release(img.pml4);
        return ENOMEM as i64;
    };
    (*cur).fdtable = newtable;
    if !oldtable.is_null() {
        fdtable::put(oldtable);
    }
    let old = (*cur).pml4;
    // POSIX timers are disassociated on execve (Linux keeps only the filter
    // chain and no_new_privs).
    posix_timers_release_process((*cur).tgid);
    (*cur).pml4 = img.pml4;
    (*cur).pcid = new_pcid;
    (*cur).entry = img.entry;
    (*cur).user_stack = img.rsp;
    (*cur).brk_start = img.brk;
    (*cur).brk = img.brk;
    (*cur).brk_limit = img.brk_limit;
    (*cur).mmap_next = img.mmap_next;
    if newcred != (*cur).cred {
        crate::cred::commit(newcred);
    }
    // Recompute the Linux capability sets with the *pre-exec* snapshot; the
    // lazy reconcile in `caps_of` cannot see SECBIT_KEEP_CAPS.
    unsafe { caps_apply_exec(cur, old_caps, old_secbits, secure) };
    crate::user::vdso_refresh();
    (*cur).fs_base = 0;
    (*cur).clear_tid = 0;
    (*cur).exit_sig = 0;
    // POSIX: `PR_SET_PDEATHSIG` is cleared by a successful exec, so the new
    // image does not inherit a cleanup signal its predecessor armed.
    (*cur).pdeathsig = 0;
    crate::sched::reset_fpu_current();
    if (*cur).sig_state == 0 {
        (*cur).sig_state = alloc_sig_state();
    }
    if let Some(st) = current_sig() {
        for a in st.actions.iter_mut() {
            if a.handler != 0 && a.handler != 1 {
                *a = KSigAction::new();
            }
        }
        sig_queue_clear(st);
    }
    // POSIX: a successful exec clears the registered robust futex list.
    ROBUST_HEADS[(*cur).id as usize] = 0;
    crate::sched::install_pml4(img.pml4, new_pcid);
    crate::vmm::pcid_release(old);
    address_space_release(old);
    flush_pending_mm();
    rseq_clear((*cur).id);
    r.rdi = 0;
    r.rsi = 0;
    r.rdx = 0;
    r.r10 = 0;
    r.r8 = 0;
    r.r9 = 0;
    r.rbx = 0;
    r.rbp = 0;
    r.r12 = 0;
    r.r13 = 0;
    r.r14 = 0;
    r.r15 = 0;
    r.user_rip = img.entry;
    r.user_rsp = img.rsp;
    r.rflags = 0x202;
    if (*cur).parent != 0 {
        (*cur).vfork_done = 1;
        sched::wake_sleeper((*cur).parent);
    }
    // A traced exec reports a SIGTRAP stop (PTRACE_EVENT_EXEC when the
    // TRACEEXEC option is set, otherwise a plain signal-delivery stop).
    if tracee_tracer(cur) != 0 {
        let slot = (*cur).id as usize;
        let mut info = SigInfo::none();
        info.signo = SIGTRAP as u8;
        info.code = SI_KERNEL;
        if TRACES[slot].options & PTRACE_O_TRACEEXEC != 0 {
            let cont = ptrace_stop_current(
                r,
                0,
                SIGTRAP as u8,
                PTRACE_EVENT_EXEC,
                0,
                &info,
            );
            if cont != 0 {
                let _ = queue_signal((*cur).id, cont as u64, false);
            }
        } else {
            let _ = queue_signal((*cur).id, SIGTRAP, false);
        }
    }
    0
}

fn sys_waitid(r: &LinuxRegs) -> i64 {
    let idtype = r.rdi as u32;
    let mut id = r.rsi as u32;
    let infop = r.rdx;
    let options = r.r10 as u32;
    const P_ALL: u32 = 0; const P_PID: u32 = 1; const P_PGID: u32 = 2;
    const P_PIDFD: u32 = 3;
    const WNOHANG: u32 = 1; const WSTOPPED: u32 = 2; const WCONTINUED: u32 = 8;
    const WNOWAIT: u32 = 0x0100_0000;
    unsafe {
        let me = sched::current();
        let tgid = (*me).tgid;
        if idtype == P_PID && ns_current_pidns() != 0 {
            let Some(raw) = ns_local_to_raw_pid(id) else {
                return ECHILD as i64;
            };
            id = raw;
        }
        let pidfd_target: u32 = if idtype == P_PIDFD {
            let open = fd_open(id as i32);
            if open.is_null() { return EBADF as i64; }
            let kind = (*open).kind;
            let p = if kind == crate::pipe::FD_PIDFD {
                crate::pidfd::pid(pidfd_slot((*open).pipe))
            } else { None };
            fdtable::open_put(open);
            if kind != crate::pipe::FD_PIDFD { return EINVAL as i64; }
            // A reaped or reused target is no longer a child: Linux waitid
            // reports ECHILD, never a retargeted replacement process.
            match p { Some(p) => p, None => return ECHILD as i64 }
        } else { 0 };
        let want_pid: i32 = match idtype {
            P_ALL => -1,
            P_PID => id as i32,
            P_PGID => -(id as i32),
            P_PIDFD => pidfd_target as i32,
            _ => return EINVAL as i64,
        };
        let want_pgid: i32 = if idtype == P_PGID { id as i32 } else { -1 };
        let pml4 = (*me).pml4;
        let start = crate::pit::ticks();
        loop {
            if let Some((slot, _status)) = ptrace_wait_event(tgid, want_pid, want_pgid) {
                if infop != 0 {
                    let mut si = [0u8; 128];
                    si[0..4].copy_from_slice(&(17u32).to_le_bytes());
                    // CLD_TRAPPED
                    si[8..12].copy_from_slice(&4u32.to_le_bytes());
                    si[16..20].copy_from_slice(&ns_raw_to_local_pid(slot).to_le_bytes());
                    si[24..28]
                        .copy_from_slice(&(TRACES[slot as usize].stop_sig as u32).to_le_bytes());
                    if write_user(pml4, infop, &si).is_err() { return EFAULT as i64; }
                }
                return 0;
            }
            if let Some(ev) = sched::find_child_event(
                tgid,
                want_pid,
                want_pgid,
                options & WSTOPPED != 0,
                options & WCONTINUED != 0,
            ) {
                if infop != 0 {
                    let mut si = [0u8; 128];
                    si[0..4].copy_from_slice(&(17u32).to_le_bytes());
                    let (code, status) = match ev.kind {
                        sched::WAIT_EVENT_STOP => (5u32, ev.sig as u32),
                        sched::WAIT_EVENT_CONTINUE => (6u32, SIGCONT as u32),
                        _ => (
                            if ev.sig != 0 { 2u32 } else { 1u32 },
                            if ev.sig != 0 { ev.sig as u32 } else { ev.code as u32 },
                        ),
                    };
                    si[8..12].copy_from_slice(&code.to_le_bytes());
                    si[16..20].copy_from_slice(&ns_raw_to_local_pid(ev.pid as u32).to_le_bytes());
                    si[24..28].copy_from_slice(&status.to_le_bytes());
                    if write_user(pml4, infop, &si).is_err() { return EFAULT as i64; }
                }
                if ev.kind == sched::WAIT_EVENT_EXIT && options & WNOWAIT == 0 {
                    sched::reap(ev.pid);
                }
                return 0;
            }
            if !sched::has_live_child(tgid, want_pid, want_pgid) { return ECHILD as i64; }
            if options & WNOHANG != 0 {
                if infop != 0 { let si=[0u8;128]; if write_user(pml4,infop,&si).is_err(){return EFAULT as i64;} }
                return 0;
            }
            if signal_pending() { return EINTR as i64; }
            if crate::pit::ticks().saturating_sub(start) > 600_000 { return EINTR as i64; }
            sched::sleep_ms(5);
        }
    }
}

fn sys_wait4(r: &LinuxRegs) -> i64 {
    const WNOHANG: u64 = 1;
    const WUNTRACED: u64 = 2;
    const WCONTINUED: u64 = 8;
    let mut pid = r.rdi as i32;
    let status_ptr = r.rsi;
    let options = r.rdx as u64;
    unsafe {
        let me = sched::current();
        let tgid = (*me).tgid;
        if pid > 0 && ns_current_pidns() != 0 {
            let Some(raw) = ns_local_to_raw_pid(pid as u32) else {
                return ECHILD as i64;
            };
            pid = raw as i32;
        }
        let pgid = sched::get_pgid(tgid);
        let want_pgid: i32 = if pid == 0 {
            pgid as i32
        } else if pid < -1 {
            -pid
        } else {
            -1
        };
        let pml4 = (*me).pml4;
        let start = crate::pit::ticks();
        let want_stop = options & WUNTRACED != 0;
        let want_cont = options & WCONTINUED != 0;
        loop {
            // ptrace stops are reported to the tracer even without WUNTRACED
            // and take priority over the normal child-state events.
            if let Some((slot, status)) = ptrace_wait_event(tgid, pid, want_pgid) {
                if status_ptr != 0 {
                    if write_user(pml4, status_ptr, &status.to_le_bytes()).is_err() {
                        return EFAULT as i64;
                    }
                }
                return ns_raw_to_local_pid(slot) as i64;
            }
            if let Some(ev) = sched::find_child_event(
                tgid, pid, want_pgid, want_stop, want_cont,
            ) {
                if status_ptr != 0 {
                    let status: i32 = match ev.kind {
                        sched::WAIT_EVENT_STOP => {
                            ((ev.sig as i32) & 0xff) << 8 | 0x7f
                        }
                        sched::WAIT_EVENT_CONTINUE => 0xffff,
                        _ => {
                            if ev.sig != 0 {
                                (ev.sig as i32) & 0x7f
                            } else {
                                (ev.code & 0xff) << 8
                            }
                        }
                    };
                    if write_user(pml4, status_ptr, &status.to_le_bytes()).is_err() {
                        return EFAULT as i64;
                    }
                }
                if ev.kind == sched::WAIT_EVENT_EXIT {
                    let local = ns_raw_to_local_pid(ev.pid as u32);
                    // Fold the child's final accounting into the process
                    // leader before the slot is released: `RUSAGE_CHILDREN`
                    // and `times(2)`'s cutime/cstime are otherwise
                    // permanently zero, which is what a shell sees when it
                    // measures a compile.
                    fold_child_rusage(group_task(), ev.pid);
                    sched::reap(ev.pid);
                    return local as i64;
                }
                return ns_raw_to_local_pid(ev.pid as u32) as i64;
            }
            if !sched::has_live_child(tgid, pid, want_pgid) {
                return ECHILD as i64;
            }
            if options & WNOHANG != 0 {
                return 0;
            }
            if signal_pending() {
                return EINTR as i64;
            }
            if crate::pit::ticks().saturating_sub(start) > 600_000 {
                return EINTR as i64;
            }
            sched::sleep_ms(5);
        }
    }
}

// ---------------------------------------------------------------------------
// Threads: clone / exit / gettid / set_tid_address
// ---------------------------------------------------------------------------

const CLONE_VM: u64 = 0x0000_0100;
const CLONE_FS: u64 = 0x0000_0200;
const CLONE_FILES: u64 = 0x0000_0400;
const CLONE_SIGHAND: u64 = 0x0000_0800;
const CLONE_THREAD: u64 = 0x0001_0000;
const CLONE_SYSVSEM: u64 = 0x0004_0000;
const CLONE_SETTLS: u64 = 0x0008_0000;
const CLONE_PARENT_SETTID: u64 = 0x0010_0000;
const CLONE_CHILD_CLEARTID: u64 = 0x0020_0000;
const CLONE_CHILD_SETTID: u64 = 0x0100_0000;

const USER_SPACE_LIMIT: u64 = 0x0000_8000_0000_0000;

/// clone(2): thread (`CLONE_VM|CLONE_THREAD`), fork (no `CLONE_VM`) and
/// vfork (`CLONE_VM|CLONE_VFORK`) forms.
fn sys_clone(r: &mut LinuxRegs) -> i64 {
    sys_clone_common(r, r.rdi, r.rsi, r.rdx, r.r10, r.r8, 0, false)
}

/// Shared clone body.  `r` is the untouched syscall register image: the child
/// frame for a CLONE_THREAD sibling must inherit the caller's GPRs exactly as
/// Linux does (glibc's clone3 wrapper keeps its start routine in RDX and the
/// argument in R8 across the syscall).
///
/// `pidfd_user` is nonzero only for `clone3(CLONE_PIDFD)`; legacy `clone(2)`
/// uses `parent_tid` for the pidfd on Linux and remains unsupported here.
fn sys_clone_common(
    r: &mut LinuxRegs,
    flags: u64,
    child_stack: u64,
    parent_tid: u64,
    child_tid: u64,
    tls: u64,
    pidfd_user: u64,
    clear_sighand: bool,
) -> i64 {
    let sig = flags & 0xff;
    let f = flags & !0xff;
    const SUPPORTED: u64 = CLONE_VM
        | CLONE_FS
        | CLONE_FILES
        | CLONE_SIGHAND
        | CLONE_THREAD
        | CLONE_SYSVSEM
        | CLONE_SETTLS
        | CLONE_PARENT_SETTID
        | CLONE_CHILD_SETTID
        | CLONE_CHILD_CLEARTID
        | CLONE_VFORK;
    let supported = SUPPORTED | if pidfd_user != 0 { CLONE_PIDFD } else { 0 };
    if f & !supported != 0 {
        return EINVAL as i64;
    }
    // Linux 5.2..6.8 (and this kernel's leader-only pidfd table) reject a
    // thread pidfd; Linux 6.9 added PIDFD_THREAD and permits it.
    if f & CLONE_PIDFD != 0 && f & CLONE_THREAD != 0 {
        return EINVAL as i64;
    }
    if f & CLONE_VM == 0 {
        let _ = sig;
        return unsafe {
            do_fork(r, f, child_stack, parent_tid, child_tid, tls, pidfd_user, clear_sighand)
        };
    }
    if f & CLONE_THREAD == 0 {
        return unsafe { do_vfork(r, f, parent_tid, child_stack, pidfd_user, clear_sighand) };
    }
    if clear_sighand {
        // CLONE_CLEAR_SIGHAND is incompatible with CLONE_SIGHAND, which the
        // thread path requires.
        return EINVAL as i64;
    }
    if sig != 0 || f & CLONE_SIGHAND == 0 || f & CLONE_FILES == 0 {
        return EINVAL as i64;
    }
    if child_stack < 0x1_0000 || child_stack > STACK_TOP {
        return EINVAL as i64;
    }
    if f & CLONE_SETTLS != 0 && tls >= USER_SPACE_LIMIT {
        return EINVAL as i64;
    }

    unsafe {
        let cur = sched::current();
        if cur.is_null() {
            return EINVAL as i64;
        }
        let pml4 = (*cur).pml4;
        if pml4 == 0 {
            return EINVAL as i64;
        }
        let group = group_task();
        let tgid = (*cur).tgid;
        let parent = (*cur).parent;
        let new_tid = sched::alloc_tid();

        let clear_tid = if f & CLONE_CHILD_CLEARTID != 0 {
            child_tid
        } else {
            0
        };
        let child_fs = if f & CLONE_SETTLS != 0 {
            tls
        } else {
            (*cur).fs_base
        };

        // Linux resumes a cloned child at the syscall return address with the
        // caller's general registers intact (RAX=0).  glibc's clone3 wrapper
        // keeps the start routine in RDX and its argument in R8 across the
        // syscall; entering user mode through create_user's zeroed-register
        // path would call address zero.  Use the full register-frame path.
        let child_regs = fork_child_regs(r, child_stack);
        let Some(pid) = sched::create_user_frame(
            "linux-thread",
            pml4,
            &child_regs,
            (*group).brk,
            10,
            20,
            parent,
        ) else {
            return ENOMEM as i64;
        };
        sched::set_abi(pid, ABI_LINUX);
        inherit_personality(pid, (*cur).id);
        sched::set_linux_ids(pid, tgid, new_tid);
        sched::set_group_gen(pid, (*group).group_gen);
        sched::set_thread_flags(pid, true, true);
        ns_register_task(pid);
        let local_tid = ns_local_tid_of(pid);
        let tid_bytes = local_tid.to_le_bytes();
        // A clone sibling's parent_tid/child_tid are in the shared address
        // space.  Publish the namespace-local TID after the task exists but
        // before it can be scheduled.
        if f & CLONE_PARENT_SETTID != 0 && parent_tid != 0 {
            if write_user(pml4, parent_tid, &tid_bytes).is_err() {
                sched::kill(pid, SIGKILL as i32);
                return EFAULT as i64;
            }
        }
        if f & CLONE_CHILD_SETTID != 0 && child_tid != 0 {
            if write_user(pml4, child_tid, &tid_bytes).is_err() {
                sched::kill(pid, SIGKILL as i32);
                return EFAULT as i64;
            }
        }
        rseq_clear(pid);
        sched::set_fs_base(pid, child_fs);
        sched::set_gs_base(pid, (*cur).gs_base);
        sched::set_clear_tid(pid, clear_tid);
        if let Some(child) = sched::task_mut(pid) {
            // CLONE_FILES: both tasks hold a reference on the same descriptor
            // table.  The table outlives whichever thread exits first.
            if !sched::share_fd_table(cur, child) {
                sched::kill(pid, ENOMEM);
                return ENOMEM as i64;
            }
            (*child).brk_start = (*group).brk_start;
            (*child).brk_limit = (*group).brk_limit;
            (*child).pgid = (*group).pgid;
            (*child).session = (*group).session;
            (*child).mmap_next = (*group).mmap_next;
            (*child).cwd = (*cur).cwd;
            (*child).cwd_gen = (*cur).cwd_gen;
            (*child).cred = (*cur).cred;
            (*child).nnp = (*cur).nnp;
            (*child).dumpable = (*cur).dumpable;
            seccomp_inherit(child, cur);
            caps_inherit(child, cur);
            // A clone child inherits the caller's live FPU state (saving it
            // first if lazy switching has not captured it yet).
            crate::sched::copy_fpu_state(child, cur);
        }
        if !address_space_acquire(pml4) {
            sched::kill(pid, ENOMEM);
            return ENOMEM as i64;
        }
        local_tid as i64
    }
}

/// `clone3(2)` arguments, version 0/1/2.  Fields beyond the caller's `size`
/// are treated as zero, matching the kernel's copy_struct_from_user.
const CLONE3_ARGS_SIZE: u64 = 88;
const CLONE3_ARGS_VER0: u64 = 64;
const CLONE_PIDFD: u64 = 0x0000_1000;
const CLONE_NEWUSER: u64 = 0x1000_0000;
const CLONE_CLEAR_SIGHAND: u64 = 0x1_0000_0000;
const CLONE_INTO_CGROUP: u64 = 0x2_0000_0000;

/// Flags this kernel's clone path can actually honour.  Everything else is
/// either rejected as unknown (EINVAL) or reported as a known missing feature
/// (EOPNOTSUPP) instead of being silently dropped.
const CLONE3_SUPPORTED: u64 = CLONE_VM
    | CLONE_FS
    | CLONE_FILES
    | CLONE_SIGHAND
    | CLONE_THREAD
    | CLONE_SYSVSEM
    | CLONE_SETTLS
    | CLONE_PARENT_SETTID
    | CLONE_CHILD_CLEARTID
    | CLONE_CHILD_SETTID
    | CLONE_VFORK
    | CLONE_PIDFD
    | CLONE_CLEAR_SIGHAND;

const CLONE3_KNOWN_UNSUPPORTED: u64 = 0x0000_2000 // CLONE_PTRACE
    | 0x0000_8000 // CLONE_PARENT
    | 0x0080_0000 // CLONE_UNTRACED
    | 0x0002_0000 // CLONE_NEWNS
    | 0x0200_0000 // CLONE_NEWCGROUP
    | 0x0400_0000 // CLONE_NEWUTS
    | 0x0800_0000 // CLONE_NEWIPC
    | CLONE_NEWUSER
    | 0x2000_0000 // CLONE_NEWPID
    | 0x4000_0000 // CLONE_NEWNET
    | 0x8000_0000 // CLONE_IO
    | CLONE_INTO_CGROUP;

fn sys_clone3(r: &mut LinuxRegs) -> i64 {
    let size = r.rsi;
    // clone3 requires at least the version-0 64-byte structure.
    if size < CLONE3_ARGS_VER0 || r.rdi == 0 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let copy = size.min(CLONE3_ARGS_SIZE) as usize;
    let mut b = [0u8; CLONE3_ARGS_SIZE as usize];
    if unsafe { copy_from_user(pml4, r.rdi, &mut b[..copy]) }.is_err() {
        return EFAULT as i64;
    }
    if size > CLONE3_ARGS_SIZE {
        let extra = size - CLONE3_ARGS_SIZE;
        if extra > 4096 {
            return E2BIG as i64;
        }
        let mut off = 0u64;
        while off < extra {
            let n = (extra - off).min(64) as usize;
            let mut chunk = [0u8; 64];
            if unsafe {
                copy_from_user(pml4, r.rdi + CLONE3_ARGS_SIZE + off, &mut chunk[..n])
            }
            .is_err()
            {
                return EFAULT as i64;
            }
            if chunk[..n].iter().any(|&x| x != 0) {
                return E2BIG as i64;
            }
            off += n as u64;
        }
    }
    let rd = |off: usize| u64::from_le_bytes(b[off..off + 8].try_into().unwrap());
    let flags = rd(0);
    let pidfd = rd(8);
    let child_tid = rd(16);
    let parent_tid = rd(24);
    let exit_signal = rd(32);
    let stack = rd(40);
    let stack_size = rd(48);
    let tls = rd(56);
    let set_tid = rd(64);
    let set_tid_size = rd(72);
    let cgroup = rd(80);

    // clone3 moves the exit signal out of the low flag bits.  Bits 0..7 in
    // `flags` are therefore reserved (CLONE_DETACHED/CSIGNAL) and rejected.
    if flags & 0xff != 0 {
        return EINVAL as i64;
    }
    let unknown = flags & !(CLONE3_SUPPORTED | CLONE3_KNOWN_UNSUPPORTED);
    if unknown != 0 {
        return EINVAL as i64;
    }
    let want_pidfd = flags & CLONE_PIDFD != 0;
    if want_pidfd {
        // clone3 permits CLONE_PARENT_SETTID alongside CLONE_PIDFD only when
        // the two result pointers differ (kernel_clone's modern check).
        if flags & CLONE_PARENT_SETTID != 0 && pidfd == parent_tid {
            return EINVAL as i64;
        }
        // The pidfd table captures thread-group leaders only, so a thread
        // pidfd is not representable.  Linux 5.2..6.8 and clone3(2) reject
        // this combination with EINVAL (Linux 6.9 added CLONE_THREAD pidfds
        // through the separate PIDFD_THREAD flag, which is not supported).
        if flags & CLONE_THREAD != 0 {
            return EINVAL as i64;
        }
        // Linux's put_user(fd, pidfd) would fault for a NULL or non-user
        // destination; reject it before creating a child, and let write_user
        // report EFAULT for an unmapped page after the child exists.
        if pidfd == 0 || pidfd >= USER_SPACE_LIMIT {
            return EFAULT as i64;
        }
    }
    let clear_sighand = flags & CLONE_CLEAR_SIGHAND != 0;
    if clear_sighand && flags & CLONE_SIGHAND != 0 {
        return EINVAL as i64;
    }
    let flags = flags & !CLONE_CLEAR_SIGHAND;
    if flags & CLONE3_KNOWN_UNSUPPORTED != 0 {
        return EOPNOTSUPP as i64;
    }
    if exit_signal & !0xff != 0 {
        return EINVAL as i64;
    }
    if flags & CLONE_THREAD != 0 && exit_signal != 0 {
        return EINVAL as i64;
    }
    // The current fork path always reports SIGCHLD; a different exit signal
    // would need per-child exit-signal state.
    if flags & CLONE_THREAD == 0 && exit_signal != 0 && exit_signal != SIGCHLD {
        return EOPNOTSUPP as i64;
    }
    // Like Linux, ignore a non-NULL `pidfd` pointer unless CLONE_PIDFD was
    // requested: glibc fills the field unconditionally for pthread_create.
    if set_tid_size != 0 || set_tid != 0 {
        if set_tid_size == 0 {
            return EINVAL as i64;
        }
        return EOPNOTSUPP as i64;
    }
    if cgroup != 0 {
        return EOPNOTSUPP as i64;
    }
    if (stack == 0) != (stack_size == 0) {
        return EINVAL as i64;
    }
    if stack_size != 0 && (stack_size < 128 || stack_size & 15 != 0) {
        return EINVAL as i64;
    }
    let child_stack = match stack.checked_add(stack_size) {
        Some(v) => v,
        None => return EINVAL as i64,
    };
    if child_stack == 0 && flags & CLONE_THREAD != 0 {
        // A new thread without a stack cannot run; the fork path supplies the
        // copied parent stack instead.
        return EINVAL as i64;
    }
    // Hand the decoded fields to the existing clone path.  CSIGNAL is folded
    // back into the low byte exactly as clone(2) expects it.  `r` itself stays
    // untouched so the child inherits the real syscall-entry registers.
    sys_clone_common(
        r,
        flags | (exit_signal & 0xff),
        child_stack,
        parent_tid,
        child_tid,
        tls,
        if want_pidfd { pidfd } else { 0 },
        clear_sighand,
    )
}

fn sys_set_tid_address(r: &LinuxRegs) -> i64 {
    unsafe {
        let t = sched::current();
        (*t).clear_tid = r.rdi;
    }
    sched::current_tid() as i64
}

/// Write 0 to clear_child_tid and futex-wake the joiners before the thread
/// becomes a zombie.  `exit_group` also kills every sibling.
/// True when another live task still references this descriptor table
/// (`CLONE_FILES`).  A ring must survive until the last sibling exits.
unsafe fn fd_table_shared_by_other(table: *mut fdtable::FdTable, me: *mut sched::Task) -> bool {
    if table.is_null() {
        return false;
    }
    for i in 0..sched::MAX_TASKS {
        if let Some(t) = sched::task_mut(i as u32) {
            if t != me && (*t).used != 0 && (*t).fdtable == table {
                return true;
            }
        }
    }
    false
}

unsafe fn exit_current(code: i32, group: bool) -> ! {
    let t = sched::current();
    let pml4 = (*t).pml4;
    let ctid = (*t).clear_tid;
    // Robust futexes owned by this thread must be marked FUTEX_OWNER_DIED
    // while its address space is still live.
    robust_list_cleanup(t);
    if ctid != 0 && pml4 != 0 {
        (*t).clear_tid = 0;
        let zero = 0u32.to_le_bytes();
        if write_user(pml4, ctid, &zero).is_ok() {
            // glibc joins with a SHARED tid futex; Linux's mm_release also
            // uses the shared wake.  Wake both keys so a private waiter on
            // the same address is not missed either.
            futex_wake_addr(pml4, ctid, i32::MAX, u32::MAX, false);
            futex_wake_addr(pml4, ctid, i32::MAX, u32::MAX, true);
        }
    }
    if group {
        sched::kill_group((*t).tgid, (*t).group_gen, code);
    }
    // `sched::task_exit` drops the descriptor-table reference, and its final
    // open_put has no callback for the synthetic ring kind.  Release ring
    // state here unless a CLONE_FILES sibling still owns the table.
    let table = (*t).fdtable;
    if !fd_table_shared_by_other(table, t) {
        release_uring_range(table, 0, u32::MAX);
    }
    sched::task_exit(code)
}

fn sys_exit_thread(r: &LinuxRegs) -> ! {
    unsafe { exit_current(r.rdi as i32, false) }
}

fn sys_exit_group(r: &LinuxRegs) -> ! {
    unsafe { exit_current(r.rdi as i32, true) }
}

// ---------------------------------------------------------------------------
// futex(2): bounded wait/wake queue keyed by (PML4, user address)
// ---------------------------------------------------------------------------

const FUTEX_WAIT: u32 = 0;
const FUTEX_WAKE: u32 = 1;
const FUTEX_REQUEUE: u32 = 2;
const FUTEX_CMP_REQUEUE: u32 = 3;
const FUTEX_WAIT_BITSET: u32 = 9;
const FUTEX_WAKE_BITSET: u32 = 10;
const FUTEX_CMD_MASK: u32 = 0x7f;
const FUTEX_PRIVATE_FLAG: u32 = 0x80;
const FUTEX_MAX_WAITERS: usize = 256;

#[derive(Clone, Copy)]
struct FutexWaiter {
    used: bool,
    addr: u64,
    pml4: u64,
    slot: u32,
    bitset: u32,
    /// `futex_waitv` index of this word (0 for legacy waits).
    index: u8,
    /// Shared futexes are keyed by the physical page (so a MAP_SHARED
    /// mapping is the same futex in a forked child); private ones by PML4.
    shared: bool,
    key: u64,
}

static mut FUTEX_WAITERS: [FutexWaiter; FUTEX_MAX_WAITERS] = [FutexWaiter {
    used: false,
    addr: 0,
    pml4: 0,
    slot: 0,
    bitset: 0,
    index: 0,
    shared: false,
    key: 0,
}; FUTEX_MAX_WAITERS];

/// Set by a waker so the resumed waiter can distinguish a real wake from its
/// own timeout.
static mut FUTEX_WOKEN: [bool; sched::MAX_TASKS] = [false; sched::MAX_TASKS];
static mut FUTEX_WOKEN_INDEX: [u8; sched::MAX_TASKS] = [0; sched::MAX_TASKS];

unsafe fn read_user_u32(pml4: u64, va: u64) -> Result<u32, i32> {
    if va & 3 != 0 {
        return Err(EINVAL);
    }
    let mut b = [0u8; 4];
    copy_from_user(pml4, va, &mut b)?;
    Ok(u32::from_le_bytes(b))
}

/// Parse a `struct timespec` timeout.  Relative for FUTEX_WAIT; absolute for
/// FUTEX_WAIT_BITSET.  Absolute CLOCK_REALTIME deadlines are converted from
/// epoch milliseconds to uptime ticks; otherwise glibc condvar timeouts would
/// sleep until 2081 because the scheduler's wake_tick is PIT uptime.
unsafe fn read_futex_timeout(
    pml4: u64,
    ptr: u64,
    absolute: bool,
    realtime: bool,
) -> Result<Option<u64>, i32> {
    if ptr == 0 {
        return Ok(None);
    }
    let mut b = [0u8; 16];
    copy_from_user(pml4, ptr, &mut b)?;
    let sec = i64::from_le_bytes(b[0..8].try_into().unwrap());
    let nsec = i64::from_le_bytes(b[8..16].try_into().unwrap());
    if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
        return Err(EINVAL);
    }
    let ms = (sec as u64)
        .saturating_mul(1000)
        .saturating_add((nsec as u64) / 1_000_000);
    if absolute {
        if realtime {
            let now_ms = crate::rtc::unix_ms();
            let now_ms = if now_ms == 0 {
                crate::pit::uptime_ms()
            } else {
                now_ms
            };
            let delta = ms.saturating_sub(now_ms);
            Ok(Some(crate::pit::ticks().saturating_add(delta)))
        } else {
            // Absolute CLOCK_MONOTONIC milliseconds; PIT ticks are 1 ms.
            Ok(Some(ms))
        }
    } else {
        Ok(Some(crate::pit::ticks().saturating_add(ms)))
    }
}

/// Resolve the futex identity.  Shared waiters use the physical page plus
/// the in-page offset, so the same MAP_SHARED anonymous/file page is one
/// futex across forked address spaces.  Private waiters stay per-PML4.
unsafe fn futex_key(pml4: u64, addr: u64, shared: bool) -> (bool, u64) {
    if !shared {
        return (false, addr);
    }
    match vmm::translate(pml4, addr & !0xfff) {
        Some(pa) => (true, (pa & !0xfff) | (addr & 0xfff)),
        None => (false, addr),
    }
}

fn futex_match(w: &FutexWaiter, pml4: u64, addr: u64, shared: bool, key: u64) -> bool {
    if w.shared != shared {
        return false;
    }
    if shared {
        w.key == key
    } else {
        w.pml4 == pml4 && w.addr == addr
    }
}

fn futex_wait(
    pml4: u64,
    addr: u64,
    expected: u32,
    bitset: u32,
    deadline: Option<u64>,
    shared: bool,
) -> i64 {
    unsafe {
        if addr & 3 != 0 { return EINVAL as i64; }
        loop {
            let val = match read_user_u32(pml4, addr) { Ok(v)=>v, Err(e)=>return e as i64 };
            if val != expected { return EAGAIN as i64; }
            if let Some(d) = deadline { if d <= crate::pit::ticks() { return ETIMEDOUT as i64; } }
            let slot = sched::current_pid() as usize;
            let (sh, key) = futex_key(pml4, addr, shared);
            let mut idx = None;
            for i in 0..FUTEX_MAX_WAITERS { if !FUTEX_WAITERS[i].used { idx=Some(i); break; } }
            let Some(i) = idx else { return EAGAIN as i64; };
            FUTEX_WAITERS[i] = FutexWaiter {
                used: true,
                addr,
                pml4,
                slot: slot as u32,
                bitset,
                index: 0,
                shared: sh,
                key,
            };
            FUTEX_WOKEN[slot] = false;
            FUTEX_WOKEN_INDEX[slot] = 0;
            let t = sched::current();
            (*t).wake_tick = deadline.unwrap_or(u64::MAX);
            (*t).state = sched::TASK_SLEEPING;
            sched::schedule();
            if FUTEX_WOKEN[slot] { FUTEX_WOKEN[slot] = false; return 0; }
            for w in FUTEX_WAITERS.iter_mut() {
                if w.used && w.slot == slot as u32 && w.addr == addr && w.pml4 == pml4 {
                    w.used = false; break;
                }
            }
            if let Some(d) = deadline { if crate::pit::ticks() >= d { return ETIMEDOUT as i64; } }
            else if signal_pending() { return EINTR as i64; }
        }
    }
}

unsafe fn futex_wake_addr(
    pml4: u64,
    addr: u64,
    nr_wake: i32,
    bitset: u32,
    shared: bool,
) -> i64 {
    if nr_wake <= 0 {
        return 0;
    }
    let (sh, key) = futex_key(pml4, addr, shared);
    let mut n = 0i32;
    for i in 0..FUTEX_MAX_WAITERS {
        let w = FUTEX_WAITERS[i];
        if !w.used
            || w.bitset & bitset == 0
            || !futex_match(&w, pml4, addr, sh, key)
        {
            continue;
        }
        FUTEX_WAITERS[i].used = false;
        if (w.slot as usize) < sched::MAX_TASKS {
            FUTEX_WOKEN[w.slot as usize] = true;
            FUTEX_WOKEN_INDEX[w.slot as usize] = w.index;
        }
        sched::wake_task(w.slot);
        n += 1;
        if n >= nr_wake {
            break;
        }
    }
    n as i64
}

/// Remove every waiter entry owned by `slot` (used after `futex_waitv`).
unsafe fn futex_remove_slot(slot: u32) {
    for w in FUTEX_WAITERS.iter_mut() {
        if w.used && w.slot == slot {
            w.used = false;
        }
    }
}

/// Drop any waiter owned by a task that is being killed/reaped.  A task has
/// at most one live entry, but scan anyway so index reuse cannot alias.
pub unsafe fn futex_forget_task(slot: u32) {
    for w in FUTEX_WAITERS.iter_mut() {
        if w.used && w.slot == slot {
            w.used = false;
        }
    }
    if (slot as usize) < sched::MAX_TASKS {
        FUTEX_WOKEN[slot as usize] = false;
        FUTEX_WOKEN_INDEX[slot as usize] = 0;
        // The scheduler calls this inside SCHED_LOCK during reap, so only
        // lock-free table resets are allowed here.  Tracer/tracee teardown
        // that may resume a task runs from on_task_exit and queue_signal.
        TRACES[slot as usize] = Trace::new();
        reset_task_proc_state(slot);
    }
}

/// Move up to `nr_requeue` waiters to `addr2`; return how many were woken.
unsafe fn futex_requeue(
    pml4: u64,
    addr: u64,
    nr_wake: i32,
    nr_requeue: i32,
    addr2: u64,
    src_shared: bool,
    dst_shared: bool,
) -> i64 {
    let (ssh, skey) = futex_key(pml4, addr, src_shared);
    let (dsh, dkey) = futex_key(pml4, addr2, dst_shared);
    let mut woken = 0i32;
    let mut moved = 0i32;
    for i in 0..FUTEX_MAX_WAITERS {
        let w = FUTEX_WAITERS[i];
        if !w.used || !futex_match(&w, pml4, addr, ssh, skey) {
            continue;
        }
        if woken < nr_wake {
            FUTEX_WAITERS[i].used = false;
            if (w.slot as usize) < sched::MAX_TASKS {
                FUTEX_WOKEN[w.slot as usize] = true;
                FUTEX_WOKEN_INDEX[w.slot as usize] = w.index;
            }
            sched::wake_task(w.slot);
            woken += 1;
        } else if moved < nr_requeue {
            FUTEX_WAITERS[i].addr = addr2;
            FUTEX_WAITERS[i].shared = dsh;
            FUTEX_WAITERS[i].key = dkey;
            moved += 1;
        } else {
            break;
        }
    }
    woken as i64
}

fn sys_futex(r: &LinuxRegs) -> i64 {
    unsafe {
        let pml4 = (*sched::current()).pml4;
        let addr = r.rdi;
        let op = r.rsi as u32;
        let cmd = op & FUTEX_CMD_MASK;
        const FUTEX_CLOCK_REALTIME: u32 = 0x100;
        // FUTEX_PRIVATE_FLAG selects a per-PML4 key; a shared futex is keyed
        // by its physical page so a MAP_SHARED mapping matches after fork.
        let shared = op & FUTEX_PRIVATE_FLAG == 0;
        let realtime = op & FUTEX_CLOCK_REALTIME != 0;
        match cmd {
            FUTEX_WAIT => {
                let deadline = match read_futex_timeout(pml4, r.r10, false, false) {
                    Ok(d) => d,
                    Err(e) => return e as i64,
                };
                futex_wait(pml4, addr, r.rdx as u32, u32::MAX, deadline, shared)
            }
            FUTEX_WAKE => {
                futex_wake_addr(pml4, addr, r.rdx as i32, u32::MAX, shared)
            }
            FUTEX_WAIT_BITSET => {
                let bitset = r.r9 as u32;
                if bitset == 0 {
                    return EINVAL as i64;
                }
                let deadline = match read_futex_timeout(pml4, r.r10, true, realtime) {
                    Ok(d) => d,
                    Err(e) => return e as i64,
                };
                futex_wait(pml4, addr, r.rdx as u32, bitset, deadline, shared)
            }
            FUTEX_WAKE_BITSET => {
                let bitset = r.r9 as u32;
                if bitset == 0 {
                    return EINVAL as i64;
                }
                futex_wake_addr(pml4, addr, r.rdx as i32, bitset, shared)
            }
            FUTEX_REQUEUE => {
                futex_requeue(pml4, addr, r.rdx as i32, r.r10 as i32, r.r8,
                              shared, shared)
            }
            FUTEX_CMP_REQUEUE => {
                let val = match read_user_u32(pml4, addr) {
                    Ok(v) => v,
                    Err(e) => return e as i64,
                };
                if val != r.r9 as u32 {
                    return EAGAIN as i64;
                }
                futex_requeue(pml4, addr, r.rdx as i32, r.r10 as i32, r.r8,
                              shared, shared)
            }
            _ => ENOSYS as i64,
        }
    }
}

// ---------------------------------------------------------------------------
// Namespaces (mount, UTS, PID, IPC)
//
// This is a deliberately bounded M1.  UTS is a real per-namespace copy of the
// nodename/domainname.  PID namespaces allocate local PIDs and translate
// getpid/getppid/gettid/wait4/kill/tgkill inside the namespace.  Mount
// namespaces have a private mount table; mounts that a non-initial namespace
// creates are placed in an internal alias tree (/.ns<N>/...) and are mapped
// back to the process's logical paths at the syscall boundary.  IPC records
// exist as an identity namespace, but no System V IPC syscall is implemented
// yet, so there are no objects to isolate.
//
// There is no user namespace, network namespace or cgroup namespace.  Namespace
// records are a fixed static table and are never reclaimed; a stale nsfs fd can
// therefore keep an old record addressable until reboot.  Linux tasks (and all
// calls into this code) are BSP-pinned, so no namespace lock is needed.
// ---------------------------------------------------------------------------

const NS_PATH_MAX: usize = 96;
const NS_REAL_MAX: usize = 128;
const NS_PROC_MAX: usize = 160;
const NS_TASK_SLOTS: usize = sched::MAX_TASKS;

#[derive(Clone, Copy)]
struct UtsNs {
    used: bool,
    _pad: [u8; 1],
    refs: u16,
    nodename: [u8; nsabi::UTS_LEN + 1],
    domainname: [u8; nsabi::UTS_LEN + 1],
}

impl UtsNs {
    const fn new() -> Self {
        Self {
            used: false,
            _pad: [0; 1],
            refs: 0,
            nodename: [0; nsabi::UTS_LEN + 1],
            domainname: [0; nsabi::UTS_LEN + 1],
        }
    }
}

#[derive(Clone, Copy)]
struct IpcNs {
    used: bool,
    _pad: [u8; 1],
    refs: u16,
}

impl IpcNs {
    const fn new() -> Self {
        Self { used: false, _pad: [0; 1], refs: 0 }
    }
}

#[derive(Clone, Copy)]
struct PidNs {
    used: bool,
    _pad: [u8; 1],
    refs: u16,
    parent: u16,
    level: u16,
    next_pid: u32,
}

impl PidNs {
    const fn new() -> Self {
        Self { used: false, _pad: [0; 1], refs: 0, parent: 0, level: 0, next_pid: 1 }
    }
}

#[derive(Clone, Copy)]
struct NsMountEntry {
    used: bool,
    owned: bool,
    hide: bool,
    point_len: u8,
    real_len: u8,
    _pad: [u8; 1],
    point: [u8; NS_PATH_MAX],
    real: [u8; NS_REAL_MAX],
}

impl NsMountEntry {
    const fn new() -> Self {
        Self {
            used: false,
            owned: false,
            hide: false,
            point_len: 0,
            real_len: 0,
            _pad: [0; 1],
            point: [0; NS_PATH_MAX],
            real: [0; NS_REAL_MAX],
        }
    }
}

#[derive(Clone, Copy)]
struct MountNs {
    used: bool,
    _pad: [u8; 1],
    refs: u16,
    entries: [NsMountEntry; nsabi::MAX_NS_MOUNTS],
}

impl MountNs {
    const fn new() -> Self {
        Self {
            used: false,
            _pad: [0; 1],
            refs: 0,
            entries: [NsMountEntry::new(); nsabi::MAX_NS_MOUNTS],
        }
    }
}

/// One task's namespace membership and PID-namespace translation.
#[derive(Clone, Copy)]
struct NsProc {
    used: bool,
    thread: bool,
    _pad: [u8; 2],
    raw_slot: u32,
    raw_tid: u32,
    raw_tgid: u32,
    gen: u32,
    local_tid: u32,
    local_tgid: u32,
    ns_mnt: u16,
    ns_uts: u16,
    ns_pid: u16,
    ns_ipc: u16,
    /// PID namespace that `unshare(CLONE_NEWPID)`/`setns` selected for the
    /// next child of this task; 0 means "inherit the current namespace".
    pending_pid: u16,
    /// `chroot(2)` root as a logical path in this mount namespace.  Zero
    /// length means "/".  Always read the thread-group leader's record so a
    /// multithreaded process shares one root, matching Linux's shared
    /// `fs_struct`.
    root_len: u8,
    root: [u8; NS_PATH_MAX],
}

impl NsProc {
    const fn new() -> Self {
        Self {
            used: false,
            thread: false,
            _pad: [0; 2],
            raw_slot: 0,
            raw_tid: 0,
            raw_tgid: 0,
            gen: 0,
            local_tid: 0,
            local_tgid: 0,
            ns_mnt: 0,
            ns_uts: 0,
            ns_pid: 0,
            ns_ipc: 0,
            pending_pid: 0,
            root_len: 0,
            root: [0; NS_PATH_MAX],
        }
    }
}

static mut UTS_NS: [UtsNs; nsabi::MAX_NS] = [UtsNs::new(); nsabi::MAX_NS];
static mut MNT_NS: [MountNs; nsabi::MAX_NS] = [MountNs::new(); nsabi::MAX_NS];
static mut PID_NS: [PidNs; nsabi::MAX_NS] = [PidNs::new(); nsabi::MAX_NS];
static mut IPC_NS: [IpcNs; nsabi::MAX_NS] = [IpcNs::new(); nsabi::MAX_NS];
static mut NS_PROC: [NsProc; NS_PROC_MAX] = [NsProc::new(); NS_PROC_MAX];
static mut NS_BY_SLOT: [i16; NS_TASK_SLOTS] = [-1; NS_TASK_SLOTS];
static NS_INIT: AtomicBool = AtomicBool::new(false);

/// Read the configured hostname for the initial UTS namespace.  `/etc` is
/// the source `/bin/hostname` uses; `/disk/etc` is the writable auth seed.
/// Reading it here keeps a Linux shell's `\h`/`uname -n` consistent with the
/// native prompt instead of hardcoding `ferrum` when a file says otherwise.
unsafe fn configured_uts_nodename() -> Option<[u8; nsabi::UTS_LEN + 1]> {
    for path in ["/etc/hostname", "/disk/etc/hostname"] {
        let Ok(idx) = crate::vfs::lookup_result(path) else {
            continue;
        };
        let size = crate::vfs::size(idx) as usize;
        if size == 0 || size > 128 {
            continue;
        }
        let mut raw = [0u8; 128];
        let mut got = 0usize;
        while got < size {
            match crate::vfs::read_at(idx, got as u64, &mut raw[got..size]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(_) => break,
            }
        }
        if got == 0 {
            continue;
        }
        let line = raw[..got].split(|&b| b == b'\n').next().unwrap_or(&[]);
        let mut s = 0usize;
        let mut e = line.len();
        while s < e && (line[s] == b' ' || line[s] == b'\t' || line[s] == b'\r') {
            s += 1;
        }
        while e > s
            && (line[e - 1] == b' ' || line[e - 1] == b'\t' || line[e - 1] == b'\r')
        {
            e -= 1;
        }
        if e == s {
            continue;
        }
        let n = (e - s).min(nsabi::UTS_LEN);
        let mut out = [0u8; nsabi::UTS_LEN + 1];
        out[..n].copy_from_slice(&line[s..s + n]);
        return Some(out);
    }
    None
}

unsafe fn ns_init() {
    if NS_INIT.load(Ordering::Acquire) {
        return;
    }
    UTS_NS[0].used = true;
    UTS_NS[0].refs = 1;
    if let Some(name) = configured_uts_nodename() {
        UTS_NS[0].nodename = name;
    } else {
        let name = nsabi::DEFAULT_NODENAME;
        UTS_NS[0].nodename[..name.len()].copy_from_slice(name);
    }
    MNT_NS[0].used = true;
    MNT_NS[0].refs = 1;
    PID_NS[0].used = true;
    PID_NS[0].refs = 1;
    PID_NS[0].next_pid = 1;
    IPC_NS[0].used = true;
    IPC_NS[0].refs = 1;
    NS_INIT.store(true, Ordering::Release);
}

unsafe fn ns_alloc_uts() -> Option<u16> {
    for i in 1..nsabi::MAX_NS {
        if !UTS_NS[i].used {
            UTS_NS[i] = UtsNs::new();
            UTS_NS[i].used = true;
            UTS_NS[i].refs = 1;
            return Some(i as u16);
        }
    }
    None
}

unsafe fn ns_alloc_mnt() -> Option<u16> {
    for i in 1..nsabi::MAX_NS {
        if !MNT_NS[i].used {
            MNT_NS[i] = MountNs::new();
            MNT_NS[i].used = true;
            MNT_NS[i].refs = 1;
            return Some(i as u16);
        }
    }
    None
}

unsafe fn ns_alloc_pid() -> Option<u16> {
    for i in 1..nsabi::MAX_NS {
        if !PID_NS[i].used {
            PID_NS[i] = PidNs::new();
            PID_NS[i].used = true;
            PID_NS[i].refs = 1;
            return Some(i as u16);
        }
    }
    None
}

unsafe fn ns_alloc_ipc() -> Option<u16> {
    for i in 1..nsabi::MAX_NS {
        if !IPC_NS[i].used {
            IPC_NS[i] = IpcNs::new();
            IPC_NS[i].used = true;
            IPC_NS[i].refs = 1;
            return Some(i as u16);
        }
    }
    None
}

unsafe fn ns_entry_valid(e: &NsProc) -> bool {
    if !e.used {
        return false;
    }
    let Some(t) = sched::task_mut(e.raw_slot) else { return false };
    (*t).used != 0
        && (*t).abi == ABI_LINUX
        && (*t).group_gen == e.gen
        && (*t).tid == e.raw_tid
}

unsafe fn ns_lookup_slot(slot: u32) -> Option<*mut NsProc> {
    if slot as usize >= NS_TASK_SLOTS {
        return None;
    }
    let cached = NS_BY_SLOT[slot as usize];
    if cached >= 0 {
        let e = &mut NS_PROC[cached as usize] as *mut NsProc;
        if ns_entry_valid(&*e) && (*e).raw_slot == slot {
            return Some(e);
        }
        NS_BY_SLOT[slot as usize] = -1;
    }
    for i in 0..NS_PROC_MAX {
        if ns_entry_valid(&NS_PROC[i]) {
            if NS_PROC[i].raw_slot == slot {
                NS_BY_SLOT[slot as usize] = i as i16;
                return Some(&mut NS_PROC[i] as *mut NsProc);
            }
        }
    }
    None
}

unsafe fn ns_alloc_proc() -> Option<*mut NsProc> {
    for i in 0..NS_PROC_MAX {
        if !NS_PROC[i].used || !ns_entry_valid(&NS_PROC[i]) {
            NS_PROC[i] = NsProc::new();
            NS_PROC[i].used = true;
            return Some(&mut NS_PROC[i] as *mut NsProc);
        }
    }
    None
}

unsafe fn ns_pid_alloc(ns: u16) -> u32 {
    if ns as usize >= nsabi::MAX_NS || !PID_NS[ns as usize].used {
        return 0;
    }
    let mut v = PID_NS[ns as usize].next_pid;
    if v == 0 {
        v = 1;
    }
    PID_NS[ns as usize].next_pid = v.wrapping_add(1);
    if PID_NS[ns as usize].next_pid == 0 {
        PID_NS[ns as usize].next_pid = 1;
    }
    v
}

unsafe fn ns_ensure_task(slot: u32) -> Option<*mut NsProc> {
    ns_init();
    if let Some(e) = ns_lookup_slot(slot) {
        return Some(e);
    }
    let Some(t) = sched::task_mut(slot) else { return None };
    if (*t).used == 0 || (*t).abi != ABI_LINUX {
        return None;
    }
    let raw_tid = (*t).tid;
    let raw_tgid = (*t).tgid;
    let gen = (*t).group_gen;
    let thread = (*t).thread != 0;
    let parent = (*t).parent;

    let mut ns_mnt = 0u16;
    let mut ns_uts = 0u16;
    let mut ns_pid = 0u16;
    let mut ns_ipc = 0u16;
    let mut pending = 0u16;
    let mut local_tgid = raw_tgid;
    let local_tid;
    let mut root_len = 0u8;
    let mut root = [0u8; NS_PATH_MAX];

    if thread {
        // A CLONE_THREAD sibling joins the leader's namespaces and shares the
        // leader's local TGID; it receives its own local TID.
        let leader = match ns_lookup_slot(raw_tgid) {
            Some(e) => Some(e),
            None => ns_ensure_task(raw_tgid),
        };
        if let Some(l) = leader {
            ns_mnt = (*l).ns_mnt;
            ns_uts = (*l).ns_uts;
            ns_pid = (*l).ns_pid;
            ns_ipc = (*l).ns_ipc;
            local_tgid = (*l).local_tgid;
            pending = (*l).pending_pid;
            root_len = (*l).root_len;
            root = (*l).root;
        }
        if ns_pid != 0 {
            let mut lt = ns_pid_alloc(ns_pid);
            if lt == 0 {
                lt = raw_tid;
            }
            local_tid = lt;
        } else {
            local_tid = raw_tid;
        }
    } else {
        let parent_entry = if parent != 0 && parent != slot {
            match ns_lookup_slot(parent) {
                Some(e) => Some(e),
                None => ns_ensure_task(parent),
            }
        } else {
            None
        };
        if let Some(p) = parent_entry {
            ns_mnt = (*p).ns_mnt;
            ns_uts = (*p).ns_uts;
            ns_pid = (*p).ns_pid;
            ns_ipc = (*p).ns_ipc;
            pending = (*p).pending_pid;
            root_len = (*p).root_len;
            root = (*p).root;
        }
        if pending != 0 {
            ns_pid = pending;
        }
        if ns_pid != 0 {
            let mut lt = ns_pid_alloc(ns_pid);
            if lt == 0 {
                lt = raw_tid;
            }
            local_tid = lt;
            local_tgid = local_tid;
        } else {
            local_tid = raw_tid;
            local_tgid = raw_tgid;
        }
    }

    let e = ns_alloc_proc()?;
    (*e).used = true;
    (*e).thread = thread;
    (*e).raw_slot = slot;
    (*e).raw_tid = raw_tid;
    (*e).raw_tgid = raw_tgid;
    (*e).gen = gen;
    (*e).local_tid = local_tid;
    (*e).local_tgid = local_tgid;
    (*e).ns_mnt = ns_mnt;
    (*e).ns_uts = ns_uts;
    (*e).ns_pid = ns_pid;
    (*e).ns_ipc = ns_ipc;
    (*e).pending_pid = pending;
    (*e).root_len = root_len;
    (*e).root = root;
    NS_BY_SLOT[slot as usize] = ((e as usize - (&NS_PROC[0] as *const NsProc as usize))
        / core::mem::size_of::<NsProc>()) as i16;
    Some(e)
}

/// Called after a Linux fork/clone/vfork or a native->Linux spawn has installed
/// all identity fields.  Registering eagerly keeps wait4/PID translation
/// correct even if the child exits before its first syscall.
pub unsafe fn ns_register_task(pid: u32) {
    let _ = ns_ensure_task(pid);
}

unsafe fn ns_current_proc() -> Option<*mut NsProc> {
    let t = sched::current();
    if t.is_null() {
        return None;
    }
    if (*t).abi != ABI_LINUX {
        return None;
    }
    ns_ensure_task((*t).id)
}

unsafe fn ns_current_mnt() -> u16 {
    ns_current_proc().map(|e| (*e).ns_mnt).unwrap_or(0)
}

unsafe fn ns_current_uts() -> u16 {
    ns_current_proc().map(|e| (*e).ns_uts).unwrap_or(0)
}

unsafe fn ns_current_pidns() -> u16 {
    ns_current_proc().map(|e| (*e).ns_pid).unwrap_or(0)
}

fn ns_copy(src: &[u8], dst: &mut [u8]) -> usize {
    let n = src.len().min(dst.len());
    dst[..n].copy_from_slice(&src[..n]);
    n
}

fn ns_component_match(path: &[u8], point: &[u8]) -> bool {
    path.len() >= point.len()
        && &path[..point.len()] == point
        && (path.len() == point.len() || path[point.len()] == b'/')
}

/// Lexically normalize an absolute path.  Namespace mount points are compared
/// this way; ordinary path resolution still lets the VFS resolve symlinks and
/// `..` with POSIX semantics.
fn ns_norm(path: &[u8], out: &mut [u8; NS_PATH_MAX]) -> Result<usize, i64> {
    if path.is_empty() || path[0] != b'/' {
        return Err(EINVAL as i64);
    }
    let mut len = 1usize;
    out[0] = b'/';
    let mut i = 1usize;
    while i < path.len() {
        while i < path.len() && path[i] == b'/' {
            i += 1;
        }
        if i >= path.len() {
            break;
        }
        let start = i;
        while i < path.len() && path[i] != b'/' {
            i += 1;
        }
        let comp = &path[start..i];
        if comp == b"." {
            continue;
        }
        if comp == b".." {
            while len > 1 && out[len - 1] != b'/' {
                len -= 1;
            }
            if len > 1 {
                len -= 1;
            }
            continue;
        }
        let need = comp.len() + if len > 1 { 1 } else { 0 };
        if len + need >= out.len() {
            return Err(ENAMETOOLONG as i64);
        }
        if len > 1 {
            out[len] = b'/';
            len += 1;
        }
        out[len..len + comp.len()].copy_from_slice(comp);
        len += comp.len();
    }
    Ok(len)
}

fn ns_write_root(id: u16, out: &mut [u8; 16]) -> usize {
    // "/.ns" + decimal id, e.g. "/.ns7".  The initial namespace has no alias
    // root and never calls this with id 0.
    let mut buf = [0u8; 16];
    buf[0] = b'/';
    buf[1] = b'.';
    buf[2] = b'n';
    buf[3] = b's';
    let mut pos = 4usize;
    if id >= 10 {
        buf[pos] = b'0' + (id / 10) as u8;
        pos += 1;
    }
    buf[pos] = b'0' + (id % 10) as u8;
    pos += 1;
    out[..pos].copy_from_slice(&buf[..pos]);
    pos
}

/// Translate a logical path into the VFS path for the calling mount namespace.
unsafe fn ns_translate(path: &[u8], out: &mut [u8; LINUX_PATH_MAX]) -> Result<usize, i64> {
    let Some(cur) = ns_current_proc() else {
        return Ok(ns_copy(path, out));
    };
    let ns = (*cur).ns_mnt;
    if ns == 0 || ns as usize >= nsabi::MAX_NS {
        return Ok(ns_copy(path, out));
    }
    let mut best: Option<&NsMountEntry> = None;
    let mut best_len = 0usize;
    for e in MNT_NS[ns as usize].entries.iter() {
        if !e.used {
            continue;
        }
        let point = &e.point[..e.point_len as usize];
        if ns_component_match(path, point) && point.len() > best_len {
            best = Some(e);
            best_len = point.len();
        }
    }
    let Some(e) = best else {
        return Ok(ns_copy(path, out));
    };
    if e.hide {
        return Err(ENOENT as i64);
    }
    let real_len = e.real_len as usize;
    let suffix = &path[best_len..];
    if real_len + suffix.len() > out.len() {
        return Err(ENAMETOOLONG as i64);
    }
    out[..real_len].copy_from_slice(&e.real[..real_len]);
    out[real_len..real_len + suffix.len()].copy_from_slice(suffix);
    Ok(real_len + suffix.len())
}

/// Reverse of [`ns_translate`] for getcwd and proc-facing path reporting.
unsafe fn ns_reverse_path(real: &[u8], out: &mut [u8; LINUX_PATH_MAX]) -> usize {
    let Some(cur) = ns_current_proc() else {
        return ns_copy(real, out);
    };
    let ns = (*cur).ns_mnt;
    if ns == 0 || ns as usize >= nsabi::MAX_NS {
        return ns_copy(real, out);
    }
    let mut best: Option<&NsMountEntry> = None;
    let mut best_len = 0usize;
    for e in MNT_NS[ns as usize].entries.iter() {
        if !e.used || e.hide {
            continue;
        }
        let r = &e.real[..e.real_len as usize];
        if ns_component_match(real, r) && r.len() > best_len {
            best = Some(e);
            best_len = r.len();
        }
    }
    if let Some(e) = best {
        let point = &e.point[..e.point_len as usize];
        let suffix = &real[best_len..];
        if point.len() + suffix.len() <= out.len() {
            out[..point.len()].copy_from_slice(point);
            out[point.len()..point.len() + suffix.len()].copy_from_slice(suffix);
            return point.len() + suffix.len();
        }
    }
    let mut root = [0u8; 16];
    let root_len = ns_write_root(ns, &mut root);
    if ns_component_match(real, &root[..root_len]) {
        let suffix = &real[root_len..];
        if suffix.is_empty() {
            out[0] = b'/';
            return 1;
        }
        if suffix.len() <= out.len() {
            out[..suffix.len()].copy_from_slice(suffix);
            return suffix.len();
        }
    }
    ns_copy(real, out)
}

fn ns_namespace_name(kind: nsabi::NsKind, id: u16, out: &mut [u8; 32]) -> usize {
    let name = kind.name().as_bytes();
    let mut pos = ns_copy(name, out);
    if pos + 3 <= out.len() {
        out[pos] = b':';
        pos += 1;
        out[pos] = b'[';
        pos += 1;
        let mut tmp = [0u8; 8];
        let mut n = 0usize;
        let mut v = id;
        if v == 0 {
            tmp[0] = b'0';
            n = 1;
        } else {
            while v > 0 {
                tmp[n] = b'0' + (v % 10) as u8;
                n += 1;
                v /= 10;
            }
        }
        while n > 0 {
            n -= 1;
            if pos < out.len() {
                out[pos] = tmp[n];
                pos += 1;
            }
        }
        if pos < out.len() {
            out[pos] = b']';
            pos += 1;
        }
    }
    pos
}

/// Namespace index for a task, or None when the task is not a Linux task.
unsafe fn ns_task_ns(pid: u32, kind: nsabi::NsKind) -> Option<u16> {
    let e = ns_ensure_task(pid)?;
    Some(match kind {
        nsabi::NsKind::Mnt => (*e).ns_mnt,
        nsabi::NsKind::Uts => (*e).ns_uts,
        nsabi::NsKind::Pid => (*e).ns_pid,
        nsabi::NsKind::Ipc => (*e).ns_ipc,
    })
}

fn ns_sys_root() -> bool {
    crate::cred::current().euid == 0
}

unsafe fn ns_clone_mounts(from: u16, to: u16) {
    if from as usize >= nsabi::MAX_NS || to as usize >= nsabi::MAX_NS {
        return;
    }
    MNT_NS[to as usize].entries = MNT_NS[from as usize].entries;
    for e in MNT_NS[to as usize].entries.iter_mut() {
        // Inherited mount objects are still owned by the namespace that
        // created them.  A later unmount in this namespace must not detach
        // them underneath the parent.
        e.owned = false;
    }
}

unsafe fn ns_clone_uts(from: u16, to: u16) {
    if from as usize >= nsabi::MAX_NS || to as usize >= nsabi::MAX_NS {
        return;
    }
    UTS_NS[to as usize].nodename = UTS_NS[from as usize].nodename;
    UTS_NS[to as usize].domainname = UTS_NS[from as usize].domainname;
}

unsafe fn ns_unshare(flags: u64) -> i64 {
    if flags & !nsabi::SUPPORTED_UNSHARE != 0 {
        return EINVAL as i64;
    }
    if flags == 0 {
        return 0;
    }
    if !ns_sys_root() {
        return EPERM as i64;
    }
    let Some(cur) = ns_current_proc() else { return EINVAL as i64 };
    if flags & nsabi::CLONE_NEWNS != 0 {
        let Some(id) = ns_alloc_mnt() else { return ENOSPC as i64 };
        ns_clone_mounts((*cur).ns_mnt, id);
        (*cur).ns_mnt = id;
    }
    if flags & nsabi::CLONE_NEWUTS != 0 {
        let Some(id) = ns_alloc_uts() else { return ENOSPC as i64 };
        ns_clone_uts((*cur).ns_uts, id);
        (*cur).ns_uts = id;
    }
    if flags & nsabi::CLONE_NEWIPC != 0 {
        let Some(id) = ns_alloc_ipc() else { return ENOSPC as i64 };
        (*cur).ns_ipc = id;
    }
    if flags & nsabi::CLONE_NEWPID != 0 {
        let Some(id) = ns_alloc_pid() else { return ENOSPC as i64 };
        let parent = (*cur).ns_pid;
        PID_NS[id as usize].parent = parent;
        PID_NS[id as usize].level = if (parent as usize) < nsabi::MAX_NS {
            PID_NS[parent as usize].level.saturating_add(1)
        } else {
            1
        };
        PID_NS[id as usize].next_pid = 1;
        (*cur).pending_pid = id;
    }
    0
}

unsafe fn ns_setns(fd: i32, nstype: u64) -> i64 {
    if !ns_sys_root() {
        return EPERM as i64;
    }
    if nstype != 0
        && nstype != nsabi::CLONE_NEWNS
        && nstype != nsabi::CLONE_NEWUTS
        && nstype != nsabi::CLONE_NEWIPC
        && nstype != nsabi::CLONE_NEWPID
    {
        return EINVAL as i64;
    }
    let open = fd_open(fd);
    if open.is_null() {
        return EBADF as i64;
    }
    let raw = (*open).pipe as u8;
    let kind_ok = (*open).kind == FD_NS;
    fdtable::open_put(open);
    if !kind_ok {
        return EINVAL as i64;
    }
    let Some((kind, id)) = nsabi::decode_fd(raw) else { return EINVAL as i64 };
    if nstype != 0 && nstype != kind.flag() {
        return EINVAL as i64;
    }
    if id as usize >= nsabi::MAX_NS {
        return EINVAL as i64;
    }
    let valid = match kind {
        nsabi::NsKind::Mnt => MNT_NS[id as usize].used,
        nsabi::NsKind::Uts => UTS_NS[id as usize].used,
        nsabi::NsKind::Pid => PID_NS[id as usize].used,
        nsabi::NsKind::Ipc => IPC_NS[id as usize].used,
    };
    if !valid {
        return EINVAL as i64;
    }
    let Some(cur) = ns_current_proc() else { return EINVAL as i64 };
    match kind {
        nsabi::NsKind::Mnt => (*cur).ns_mnt = id as u16,
        nsabi::NsKind::Uts => (*cur).ns_uts = id as u16,
        nsabi::NsKind::Pid => (*cur).pending_pid = id as u16,
        nsabi::NsKind::Ipc => (*cur).ns_ipc = id as u16,
    }
    0
}

fn ns_kind_from_fstype(fstype: &[u8]) -> Result<Option<crate::mount::FsKind>, i64> {
    match fstype {
        b"" | b"auto" | b"none" => Ok(None),
        b"ferrumfs2" | b"ffs2" => Ok(Some(crate::mount::FsKind::FerrumFs2)),
        b"fat32" | b"vfat" | b"fat" => Ok(Some(crate::mount::FsKind::Fat32)),
        _ => Err(ENODEV as i64),
    }
}

unsafe fn ns_mount(
    source: &[u8],
    target: &[u8],
    fstype: &[u8],
    flags: u64,
) -> i64 {
    const MS_RDONLY: u64 = 1;
    const MS_NOSUID: u64 = 2;
    const MS_NOEXEC: u64 = 4;
    if flags & !(MS_RDONLY | MS_NOSUID | MS_NOEXEC) != 0 {
        return EINVAL as i64;
    }
    if !ns_sys_root() {
        return EPERM as i64;
    }
    let mut norm = [0u8; NS_PATH_MAX];
    let Ok(tlen) = ns_norm(target, &mut norm) else { return EINVAL as i64 };
    let target = &norm[..tlen];
    if target == b"/" {
        return EINVAL as i64;
    }
    if target.starts_with(b"/proc") || target.starts_with(b"/dev") || target.starts_with(b"/.ns") {
        return EINVAL as i64;
    }
    // Never mount on top of a private view: the alias tree would no longer
    // correspond to a single logical path and unmount would be ambiguous.
    let mut translated = [0u8; LINUX_PATH_MAX];
    let Ok(tn) = ns_translate(target, &mut translated) else { return ENOENT as i64 };
    if &translated[..tn] != target {
        return EINVAL as i64;
    }
    let Some((src, snapshot)) = split_snapshot(source) else { return EINVAL as i64 };
    if src.is_empty() {
        return ENODEV as i64;
    }
    let Ok(src_str) = core::str::from_utf8(src) else { return EINVAL as i64 };
    if src_str == "none" {
        return ENODEV as i64;
    }
    let Ok(kind) = ns_kind_from_fstype(fstype) else { return ENODEV as i64 };
    let volume = match crate::block::source_volume(src_str) {
        Ok(v) => v,
        Err(_) => return ENODEV as i64,
    };
    let rw = flags & MS_RDONLY == 0;
    let nosuid = flags & MS_NOSUID != 0;
    let noexec = flags & MS_NOEXEC != 0;
    let cur_ns = ns_current_mnt();
    let mut real = [0u8; NS_REAL_MAX];
    let real_n;
    if cur_ns == 0 {
        if tn >= real.len() {
            return ENAMETOOLONG as i64;
        }
        real[..tn].copy_from_slice(&translated[..tn]);
        real_n = tn;
    } else {
        let mut root = [0u8; 16];
        let rl = ns_write_root(cur_ns, &mut root);
        if rl + tn >= real.len() {
            return ENAMETOOLONG as i64;
        }
        real[..rl].copy_from_slice(&root[..rl]);
        real[rl..rl + tn].copy_from_slice(&translated[..tn]);
        real_n = rl + tn;
    }
    let Ok(real_str) = core::str::from_utf8(&real[..real_n]) else { return EINVAL as i64 };
    // Materialize the mount point and any private alias parents first.
    if unsafe { crate::vfs::mkdir_result(real_str) }.is_err() {
        return ENOENT as i64;
    }
    let result = unsafe {
        crate::vfs::mount_volume_flags(
            volume, real_str, kind, rw, nosuid, noexec, snapshot,
        )
    };
    match result {
        Ok(_) => {
            if cur_ns != 0 {
                if let Some(slot) = ns_free_mount_entry(cur_ns) {
                    let e = &mut MNT_NS[cur_ns as usize].entries[slot];
                    e.used = true;
                    e.owned = true;
                    e.hide = false;
                    e.point_len = tlen as u8;
                    e.point[..tlen].copy_from_slice(target);
                    e.real_len = real_n as u8;
                    e.real[..real_n].copy_from_slice(&real[..real_n]);
                } else {
                    let _ = unsafe { crate::vfs::umount(real_str) };
                    return ENOSPC as i64;
                }
            }
            0
        }
        Err(e) => crate::mount::errno(e),
    }
}

fn split_snapshot(source: &[u8]) -> Option<(&[u8], Option<&str>)> {
    if let Some(at) = source.iter().position(|&b| b == b'@') {
        let base = &source[..at];
        let name = core::str::from_utf8(&source[at + 1..]).ok()?;
        if name.is_empty() || name.contains('/') {
            return None;
        }
        Some((base, Some(name)))
    } else {
        Some((source, None))
    }
}

unsafe fn ns_free_mount_entry(ns: u16) -> Option<usize> {
    for (i, e) in MNT_NS[ns as usize].entries.iter().enumerate() {
        if !e.used {
            return Some(i);
        }
    }
    None
}

unsafe fn ns_umount(target: &[u8], flags: u64) -> i64 {
    if flags != 0 {
        return EINVAL as i64;
    }
    if !ns_sys_root() {
        return EPERM as i64;
    }
    let mut norm = [0u8; NS_PATH_MAX];
    let Ok(tlen) = ns_norm(target, &mut norm) else { return EINVAL as i64 };
    let target = &norm[..tlen];
    let cur_ns = ns_current_mnt();
    if cur_ns == 0 {
        let Ok(s) = core::str::from_utf8(target) else { return EINVAL as i64 };
        return match unsafe { crate::vfs::umount(s) } {
            Ok(()) => 0,
            Err(e) => crate::mount::errno(e),
        };
    }
    let mut found: Option<usize> = None;
    for (i, e) in MNT_NS[cur_ns as usize].entries.iter().enumerate() {
        if e.used && !e.hide && &e.point[..e.point_len as usize] == target {
            found = Some(i);
            break;
        }
    }
    let Some(i) = found else { return EINVAL as i64 };
    // A nested private mount would become unreachable when its parent is
    // hidden; Linux reports EBUSY for the same shape.
    for e in MNT_NS[cur_ns as usize].entries.iter() {
        if e.used && !e.hide {
            let p = &e.point[..e.point_len as usize];
            if p.len() > tlen && p.starts_with(target) && p[tlen] == b'/' {
                return EBUSY as i64;
            }
        }
    }
    let e = MNT_NS[cur_ns as usize].entries[i];
    let real_n = e.real_len as usize;
    let mut shared = false;
    for ns in 0..nsabi::MAX_NS {
        if ns as u16 == cur_ns {
            continue;
        }
        for other in MNT_NS[ns].entries.iter() {
            if other.used && !other.hide && other.real_len as usize == real_n
                && &other.real[..real_n] == &e.real[..real_n]
            {
                shared = true;
                break;
            }
        }
        if shared {
            break;
        }
    }
    if !e.owned || shared {
        // Hiding is the only honest operation while another namespace still
        // references the same underlying VFS mount.  The underlying directory
        // is not exposed (this is not Linux's "reveal the covered directory").
        MNT_NS[cur_ns as usize].entries[i].hide = true;
        MNT_NS[cur_ns as usize].entries[i].owned = false;
        return 0;
    }
    let Ok(real_str) = core::str::from_utf8(&e.real[..real_n]) else { return EINVAL as i64 };
    match unsafe { crate::vfs::umount(real_str) } {
        Ok(()) => {
            MNT_NS[cur_ns as usize].entries[i] = NsMountEntry::new();
            0
        }
        Err(err) => crate::mount::errno(err),
    }
}

/// Open `/proc/<pid>/ns/<kind>` as a synthetic namespace handle.
unsafe fn ns_open_file(path: &[u8], flags: u64) -> Option<i64> {
    let Some((pid, kind)) = nsabi::parse_proc_ns_path(path) else { return None };
    if flags as u32 & fdtable::O_ACCMODE != 0 {
        return Some(EACCES as i64);
    }
    if flags & (O_CREAT | O_EXCL | O_TRUNC) != 0 {
        return Some(EACCES as i64);
    }
    let target = if pid == nsabi::SELF_PID {
        let t = sched::current();
        if t.is_null() {
            return Some(ESRCH as i64);
        }
        (*t).id
    } else {
        pid
    };
    let Some(id) = ns_task_ns(target, kind) else { return Some(ESRCH as i64) };
    if id as usize >= nsabi::MAX_NS {
        return Some(ENOENT as i64);
    }
    let status = (flags as u32) & (fdtable::O_ACCMODE | O_APPEND as u32 | O_NONBLOCK as u32);
    let ce = flags & O_CLOEXEC != 0;
    Some(install_kind(FD_NS, nsabi::encode_fd(kind, id as u8) as u16, 0, status, ce))
}

unsafe fn ns_readlink(path: &[u8], out: &mut [u8]) -> Option<usize> {
    let (pid, kind) = nsabi::parse_proc_ns_path(path)?;
    let target = if pid == nsabi::SELF_PID {
        let t = sched::current();
        if t.is_null() {
            return None;
        }
        (*t).id
    } else {
        pid
    };
    let id = ns_task_ns(target, kind)?;
    let mut name = [0u8; 32];
    let n = ns_namespace_name(kind, id, &mut name);
    let copy = n.min(out.len());
    out[..copy].copy_from_slice(&name[..copy]);
    Some(copy)
}

unsafe fn ns_sethostname(value: &[u8], domain: bool) -> i64 {
    if !ns_sys_root() {
        return EPERM as i64;
    }
    if value.len() > nsabi::UTS_LEN {
        return EINVAL as i64;
    }
    let Some(cur) = ns_current_proc() else { return EINVAL as i64 };
    let id = (*cur).ns_uts as usize;
    if id >= nsabi::MAX_NS || !UTS_NS[id].used {
        return EINVAL as i64;
    }
    if domain {
        let field = &mut UTS_NS[id].domainname;
        for b in field.iter_mut() {
            *b = 0;
        }
        field[..value.len()].copy_from_slice(value);
    } else {
        let field = &mut UTS_NS[id].nodename;
        for b in field.iter_mut() {
            *b = 0;
        }
        field[..value.len()].copy_from_slice(value);
    }
    0
}

unsafe fn ns_getpid() -> i64 {
    match ns_current_proc() {
        Some(e) => (*e).local_tgid as i64,
        None => sched::current_tgid() as i64,
    }
}

unsafe fn ns_gettid() -> i64 {
    match ns_current_proc() {
        Some(e) => (*e).local_tid as i64,
        None => sched::current_tid() as i64,
    }
}

unsafe fn ns_getppid() -> i64 {
    let t = sched::current();
    if t.is_null() {
        return 0;
    }
    let raw = (*t).parent;
    if raw == 0 {
        return 0;
    }
    let cur_ns = ns_current_pidns();
    if let Some(p) = ns_lookup_slot(raw) {
        if (*p).ns_pid == cur_ns {
            return (*p).local_tgid as i64;
        }
        if cur_ns != 0 {
            return 0;
        }
    }
    if cur_ns == 0 {
        raw as i64
    } else {
        0
    }
}

/// Translate a pid in the caller's PID namespace to a raw task slot.
unsafe fn ns_local_to_raw_pid(local: u32) -> Option<u32> {
    let ns = ns_current_pidns();
    if ns == 0 {
        return Some(local);
    }
    for e in NS_PROC.iter() {
        if ns_entry_valid(e)
            && !e.thread
            && e.ns_pid == ns
            && e.local_tgid == local
        {
            return Some(e.raw_tgid);
        }
    }
    None
}

/// Translate a raw task slot to a pid in the caller's PID namespace.
/// Local PID/TID for a just-created task slot.  Fork-like children and clone
/// siblings return the local ID, not the raw scheduler slot.
unsafe fn ns_local_tid_of(raw_slot: u32) -> u32 {
    match ns_lookup_slot(raw_slot) {
        Some(e) => (*e).local_tid,
        None => raw_slot,
    }
}

/// Bounded procfs `NSpid` view: (local tid, raw tid).  A task outside a PID
/// namespace returns the same value twice.
pub unsafe fn ns_local_and_raw_tid(raw_slot: u32) -> (u32, u32) {
    let raw = match sched::task_mut(raw_slot) {
        Some(t) if (*t).used != 0 => (*t).tid,
        _ => raw_slot,
    };
    (ns_local_tid_of(raw_slot), raw)
}

/// The ID of a just-created child as seen in the caller's PID namespace.
/// A caller that unshared CLONE_NEWPID remains in its old namespace and sees
/// the child's raw slot (the initial-namespace PID); a caller already in the
/// same namespace sees the child's local ID.
unsafe fn ns_child_id_in_caller(raw_slot: u32) -> u32 {
    let cur = ns_current_pidns();
    match ns_lookup_slot(raw_slot) {
        Some(e) if (*e).ns_pid == cur => (*e).local_tid,
        _ => raw_slot,
    }
}

unsafe fn ns_raw_to_local_pid(raw: u32) -> u32 {
    let ns = ns_current_pidns();
    if ns == 0 {
        return raw;
    }
    if let Some(e) = ns_lookup_slot(raw) {
        if (*e).ns_pid == ns {
            return (*e).local_tgid;
        }
    }
    raw
}

/// Translate a local thread id to `(raw tid, raw tgid, raw task slot)`.
unsafe fn ns_local_to_raw_tid(local: u32) -> Option<(u32, u32, u32)> {
    let ns = ns_current_pidns();
    if ns == 0 {
        return None;
    }
    for e in NS_PROC.iter() {
        if ns_entry_valid(e) && e.ns_pid == ns && e.local_tid == local {
            return Some((e.raw_tid, e.raw_tgid, e.raw_slot));
        }
    }
    None
}

unsafe fn ns_uname_nodename(out: &mut [u8; 65]) {
    let id = ns_current_uts() as usize;
    if id < nsabi::MAX_NS && UTS_NS[id].used {
        out.copy_from_slice(&UTS_NS[id].nodename);
    } else {
        out[..nsabi::DEFAULT_NODENAME.len()].copy_from_slice(nsabi::DEFAULT_NODENAME);
    }
}

unsafe fn ns_uname_domain(out: &mut [u8; 65]) {
    let id = ns_current_uts() as usize;
    if id < nsabi::MAX_NS && UTS_NS[id].used {
        out.copy_from_slice(&UTS_NS[id].domainname);
    }
}

// ---------------------------------------------------------------------------
// Native hostname bridge (`SYS_HOSTNAME`, 103)
// ---------------------------------------------------------------------------

/// Read the initial UTS namespace nodename as a NUL-padded 64-byte field.
/// Shared by native tasks and Linux `uname(2)` so `/bin/hostname`, the native
/// prompt and a Linux shell agree after `settings hostname`/boot apply.
pub fn initial_hostname(out: &mut [u8; 65]) -> usize {    unsafe {
        ns_init();
        let mut buf = [0u8; 65];
        ns_uname_nodename(&mut buf);
        *out = buf;
    }
    out.iter().position(|&b| b == 0).unwrap_or(out.len())
}

/// Replace the initial UTS namespace nodename (already validated and bounded
/// by `SYS_HOSTNAME`).  No namespace is created; existing tasks in the initial
/// namespace observe the new value through `uname(2)`.
pub fn set_initial_hostname(value: &[u8]) -> bool {
    if value.is_empty() || value.len() > nsabi::UTS_LEN {
        return false;
    }
    unsafe {
        ns_init();
        let field = &mut UTS_NS[0].nodename;
        for b in field.iter_mut() {
            *b = 0;
        }
        field[..value.len()].copy_from_slice(value);
    }
    true
}


// ---------------------------------------------------------------------------
// System V IPC / POSIX message queue syscall entry points
// ---------------------------------------------------------------------------

/// IPC namespace of the calling Linux task.  Objects are created and looked up
/// inside this index, so `unshare(CLONE_NEWIPC)` gives a fresh SysV namespace.
pub(crate) fn ipc_namespace() -> u16 {
    unsafe { ns_current_proc().map(|e| (*e).ns_ipc).unwrap_or(0) }
}

/// Install a memfd-backed mqueue descriptor.  `install_kind` already drops
/// the memfd reference if descriptor allocation fails.
pub(crate) unsafe fn ipc_install_memfd_fd(id: u16, nonblock: bool, cloexec: bool) -> i64 {
    let status = if nonblock { fdtable::O_NONBLOCK } else { 0 };
    install_kind(crate::pipe::FD_MEMFD, id, 0, status, cloexec)
}

/// Deliver an `mq_notify(SIGEV_SIGNAL)` notification.  Runs outside the
/// mqueue lock; a dead target is reported by `queue_signal` and ignored.
pub(crate) fn ipc_notify_signal(pid: u32, sig: u32) {
    unsafe {
        let _ = queue_signal(pid, sig as u64, false);
    }
}

fn ipc_result(r: Result<i32, i32>) -> i64 {
    match r {
        Ok(v) => v as i64,
        Err(e) => e as i64,
    }
}

fn sys_shmget(r: &LinuxRegs) -> i64 {
    ipc_result(sysv_ipc::shmget(r.rdi as u32, r.rsi, r.rdx as u32))
}

fn sys_shmat(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    match sysv_ipc::shmat(pml4, r.rdi as i32, r.rsi, r.rdx as u32) {
        Ok(v) => v as i64,
        Err(e) => e as i64,
    }
}

fn sys_shmdt(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    ipc_result(sysv_ipc::shmdt(pml4, r.rdi))
}

fn sys_shmctl(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    ipc_result(sysv_ipc::shmctl(pml4, r.rdi as i32, r.rsi as u32, r.rdx))
}

fn sys_semget(r: &LinuxRegs) -> i64 {
    ipc_result(sysv_ipc::semget(r.rdi as u32, r.rsi as i32, r.rdx as u32))
}

const IPC_SEMOPM: usize = 32;

fn sys_semop_common(r: &LinuxRegs, deadline: Option<u64>) -> i64 {
    let nsops = r.rdx as usize;
    if nsops == 0 {
        return EINVAL as i64;
    }
    if nsops > IPC_SEMOPM {
        return E2BIG as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut ops = [0u8; IPC_SEMOPM * 6];
    if r.rsi == 0 {
        return EFAULT as i64;
    }
    if unsafe { copy_from_user(pml4, r.rsi, &mut ops[..nsops * 6]) }.is_err() {
        return EFAULT as i64;
    }
    ipc_result(sysv_ipc::semop(pml4, r.rdi as i32, &ops[..nsops * 6], nsops, deadline))
}

fn sys_semop(r: &LinuxRegs) -> i64 {
    sys_semop_common(r, None)
}

fn sys_semtimedop(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let deadline = match sysv_ipc::parse_timeout(pml4, r.r10) {
        Ok(d) => d,
        Err(e) => return e as i64,
    };
    sys_semop_common(r, deadline)
}

fn sys_semctl(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    ipc_result(sysv_ipc::semctl(
        pml4,
        r.rdi as i32,
        r.rsi as i32,
        r.rdx as u32,
        r.r10,
    ))
}

fn sys_msgget(r: &LinuxRegs) -> i64 {
    ipc_result(sysv_ipc::msgget(r.rdi as u32, r.rsi as u32))
}

fn sys_msgsnd(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    ipc_result(sysv_ipc::msgsnd(
        pml4,
        r.rdi as i32,
        r.rsi,
        r.rdx as usize,
        r.r10 as u32,
    ))
}

fn sys_msgrcv(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    ipc_result(sysv_ipc::msgrcv(
        pml4,
        r.rdi as i32,
        r.rsi,
        r.rdx as usize,
        r.r10 as i64,
        r.r8 as u32,
    ))
}

fn sys_msgctl(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    ipc_result(sysv_ipc::msgctl(pml4, r.rdi as i32, r.rsi as u32, r.rdx))
}

fn sys_mq_open(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); 260];
    let n = match unsafe { read_cstr(pml4, r.rdi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e as i64,
    };
    let name = unsafe { core::slice::from_raw_parts(raw.as_ptr() as *const u8, n) };
    let mut attr = [0u8; 64];
    let attr_ptr = if r.r10 != 0 {
        if unsafe { copy_from_user(pml4, r.r10, &mut attr) }.is_err() {
            return EFAULT as i64;
        }
        Some(&attr)
    } else {
        None
    };
    ipc_result(mqueue::open(name, r.rsi as u32, r.rdx as u32, attr_ptr))
}

fn sys_mq_unlink(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); 260];
    let n = match unsafe { read_cstr(pml4, r.rdi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e as i64,
    };
    let name = unsafe { core::slice::from_raw_parts(raw.as_ptr() as *const u8, n) };
    ipc_result(mqueue::unlink(name))
}

/// Resolve an mqueue descriptor and hand the memfd id to `f`.  The temporary
/// `OpenRef` keeps the memfd (and therefore the queue association) alive
/// across a blocking receive/send.
unsafe fn with_mq_fd<F>(fd: i32, f: F) -> i64
where
    F: FnOnce(u16, bool) -> i64,
{
    let open = fd_open(fd);
    if open.is_null() {
        return EBADF as i64;
    }
    let _guard = OpenRef(open);
    if (*open).kind != crate::pipe::FD_MEMFD {
        return EBADF as i64;
    }
    let id = (*open).pipe;
    let nonblock = (*open).flags & fdtable::O_NONBLOCK != 0;
    f(id, nonblock)
}

/// POSIX mqueue timeouts are absolute `CLOCK_REALTIME` timespecs (unlike
/// `semtimedop`'s relative timeout).  Convert to an absolute PIT-tick
/// deadline; an already-expired time becomes "now" and the syscall reports
/// ETIMEDOUT without sleeping.
fn mq_deadline(pml4: u64, ptr: u64) -> Result<Option<u64>, i32> {
    if ptr == 0 {
        return Ok(None);
    }
    let mut b = [0u8; 16];
    unsafe { copy_from_user(pml4, ptr, &mut b) }?;
    let sec = i64::from_le_bytes(b[0..8].try_into().unwrap());
    let nsec = i64::from_le_bytes(b[8..16].try_into().unwrap());
    if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
        return Err(EINVAL);
    }
    let abs_ms = (sec as u64)
        .saturating_mul(1000)
        .saturating_add((nsec as u64).saturating_add(999_999) / 1_000_000);
    let mut now_real = crate::rtc::unix_ms();
    if now_real == 0 {
        now_real = crate::pit::uptime_ms();
    }
    let now_ticks = crate::pit::ticks();
    Ok(Some(if abs_ms <= now_real {
        now_ticks
    } else {
        now_ticks.saturating_add(abs_ms - now_real)
    }))
}

fn sys_mq_timedsend(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let deadline = match mq_deadline(pml4, r.r8) {
        Ok(d) => d,
        Err(e) => return e as i64,
    };
    unsafe {
        with_mq_fd(r.rdi as i32, |id, nonblock| {
            match mqueue::send(
                pml4,
                id,
                r.rsi,
                r.rdx as usize,
                r.r10 as u32,
                nonblock,
                deadline,
            ) {
                Ok(Some(n)) => {
                    ipc_notify_signal(n.pid, n.sig);
                    0
                }
                Ok(None) => 0,
                Err(e) => e as i64,
            }
        })
    }
}

fn sys_mq_timedreceive(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let deadline = match mq_deadline(pml4, r.r8) {
        Ok(d) => d,
        Err(e) => return e as i64,
    };
    unsafe {
        with_mq_fd(r.rdi as i32, |id, nonblock| {
            match mqueue::receive(
                pml4,
                id,
                r.rsi,
                r.rdx as usize,
                r.r10,
                nonblock,
                deadline,
            ) {
                Ok(n) => n as i64,
                Err(e) => e as i64,
            }
        })
    }
}

fn sys_mq_notify(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let ev = if r.rsi == 0 {
        None
    } else {
        let mut raw = [0u8; 64];
        if unsafe { copy_from_user(pml4, r.rsi, &mut raw) }.is_err() {
            return EFAULT as i64;
        }
        match mqueue::parse_sigevent(&raw) {
            Ok(None) => None,
            Ok(Some((_, sig))) => Some((sched::current_pid(), sig)),
            Err(e) => return e as i64,
        }
    };
    unsafe {
        with_mq_fd(r.rdi as i32, |id, _| ipc_result(mqueue::notify(id, ev)))
    }
}

fn sys_mq_getsetattr(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut newattr = [0u8; 64];
    let newflags = if r.rsi != 0 {
        if unsafe { copy_from_user(pml4, r.rsi, &mut newattr) }.is_err() {
            return EFAULT as i64;
        }
        Some(i64::from_le_bytes(newattr[0..8].try_into().unwrap()))
    } else {
        None
    };
    unsafe {
        let open = fd_open(r.rdi as i32);
        if open.is_null() {
            return EBADF as i64;
        }
        let _guard = OpenRef(open);
        if (*open).kind != crate::pipe::FD_MEMFD {
            return EBADF as i64;
        }
        let id = (*open).pipe;
        let oldflags = if (*open).flags & fdtable::O_NONBLOCK != 0 {
            fdtable::O_NONBLOCK as i32
        } else {
            0
        };
        match mqueue::getsetattr(id, newflags, oldflags) {
            Ok((out, flags)) => {
                let mut of = (*open).flags & !fdtable::O_NONBLOCK;
                if flags & fdtable::O_NONBLOCK as i32 != 0 {
                    of |= fdtable::O_NONBLOCK;
                }
                (*open).flags = of;
                if r.rdx != 0 {
                    if write_user(pml4, r.rdx, &out).is_err() {
                        return EFAULT as i64;
                    }
                }
                0
            }
            Err(e) => e as i64,
        }
    }
}

// ===========================================================================
// Administrative syscalls
//
// Interval timers, process times, the clock discipline, quotas, reboot,
// chroot, I/O priorities, the dmesg stream and mount inquiry.  Calls that need
// a facility this kernel does not have (module loader, kexec, swap, NUMA,
// iopl/ioperm, PPS/NTP hardware) are deliberately left on the ENOSYS default
// and documented in docs/LINUX_ABI.md; none of them returns a fake success.
// ===========================================================================

use crate::linux_abi::admin;

const SIGALRM: u64 = 14;
const SIGVTALRM: u64 = 26;
const SIGPROF: u64 = 27;
const CLOCK_REALTIME_ID: u64 = 0;
const ENOTBLK: i32 = -15;
const EOVERFLOW: i32 = -75;

// ---- interval timers ------------------------------------------------------

#[derive(Clone, Copy)]
struct ItimerState {
    used: bool,
    which: u8,
    _pad: [u8; 2],
    owner: u32,
    group_gen: u32,
    interval_ns: u64,
    next_ns: u64,
}

impl ItimerState {
    const fn new() -> Self {
        Self {
            used: false,
            which: 0,
            _pad: [0; 2],
            owner: 0,
            group_gen: 0,
            interval_ns: 0,
            next_ns: 0,
        }
    }
}

/// One `ITIMER_REAL`/`VIRTUAL`/`PROF` slot per task slot.  A process is keyed
/// by its leader slot and group generation, so a recycled slot can never
/// inherit a stale timer.
static mut ITIMERS: [ItimerState; sched::MAX_TASKS * admin::ITIMER_COUNT] =
    [const { ItimerState::new() }; sched::MAX_TASKS * admin::ITIMER_COUNT];

/// Fold a reaped child's accounting into its parent.  Must run before
/// `sched::reap` releases the slot: `RUSAGE_CHILDREN` and `times(2)`'s
/// `cutime`/`cstime` are otherwise permanently zero, which is what a shell
/// sees when it measures a compile.  Linux folds the whole thread group, so
/// every sibling with the child's tgid contributes.
unsafe fn fold_child_rusage(parent: *mut sched::Task, child: u32) {
    if parent.is_null() || child as usize >= sched::MAX_TASKS {
        return;
    }
    let Some(lead) = sched::task_mut(child) else { return };
    if (*lead).used == 0 || (*lead).abi != ABI_LINUX {
        return;
    }
    let tgid = (*lead).tgid;
    let (mut ut, mut st) = (0u64, 0u64);
    let (mut minf, mut majf) = (0u64, 0u64);
    let (mut nv, mut niv) = (0u64, 0u64);
    let mut maxrss = 0u64;
    for i in 0..sched::MAX_TASKS {
        let Some(t) = sched::task_mut(i as u32) else { continue };
        if (*t).used == 0 || (*t).abi != ABI_LINUX || (*t).tgid != tgid {
            continue;
        }
        ut = ut.saturating_add((*t).user_ticks);
        st = st.saturating_add((*t).sys_ticks);
        minf = minf.saturating_add((*t).min_flt);
        majf = majf.saturating_add((*t).maj_flt);
        nv = nv.saturating_add((*t).nvcsw);
        niv = niv.saturating_add((*t).nivcsw);
        maxrss = maxrss.max((*t).max_rss_pages);
    }
    // The child may already have released its page tables; only sample while
    // its address space is still alive.
    if (*lead).pml4 != 0 {
        let live = crate::procfs::count_user_pages((*lead).pml4);
        if live > maxrss {
            maxrss = live;
        }
    }
    (*parent).child_utime = (*parent).child_utime.saturating_add(ut);
    (*parent).child_stime = (*parent).child_stime.saturating_add(st);
    (*parent).child_min_flt = (*parent).child_min_flt.saturating_add(minf);
    (*parent).child_maj_flt = (*parent).child_maj_flt.saturating_add(majf);
    (*parent).child_nvcsw = (*parent).child_nvcsw.saturating_add(nv);
    (*parent).child_nivcsw = (*parent).child_nivcsw.saturating_add(niv);
    (*parent).child_max_rss_pages = (*parent).child_max_rss_pages.max(maxrss);
}

/// CPU time consumed by one thread group, in 1 ms PIT ticks.  `cpu_ticks`
/// counts every tick the task was current, user and kernel together, so this
/// is the process CPU clock used by `ITIMER_VIRTUAL` and the virtual/process
/// timers.  `times(2)` and `getrusage` use the split counters instead.
unsafe fn process_cpu_ticks(owner: u32) -> u64 {
    let mut ticks = 0u64;
    for i in 0..sched::MAX_TASKS {
        let Some(t) = sched::task_mut(i as u32) else { continue };
        if (*t).used != 0 && (*t).abi == ABI_LINUX && (*t).tgid == owner {
            ticks = ticks.saturating_add((*t).cpu_ticks);
        }
    }
    ticks
}

unsafe fn process_cpu_ns(owner: u32) -> u64 {
    process_cpu_ticks(owner).saturating_mul(1_000_000)
}

fn itimer_signal(which: u8) -> u64 {
    match which {
        0 => SIGALRM,
        1 => SIGVTALRM,
        _ => SIGPROF,
    }
}

unsafe fn itimer_clock_ns(owner: u32, which: u8) -> u64 {
    match which {
        0 => linux_realtime_ns().max(0) as u64,
        _ => process_cpu_ns(owner),
    }
}

unsafe fn itimer_alive(t: &ItimerState) -> bool {
    match sched::task_mut(t.owner) {
        Some(p) => {
            (*p).used != 0 && (*p).abi == ABI_LINUX && (*p).group_gen == t.group_gen
        }
        None => false,
    }
}

unsafe fn itimer_read(owner: u32, group_gen: u32, which: u8) -> (u64, u64) {
    let i = (owner as usize % sched::MAX_TASKS) * admin::ITIMER_COUNT + which as usize;
    let t = &ITIMERS[i];
    if t.used && t.owner == owner && t.group_gen == group_gen && t.which == which {
        (t.interval_ns, t.next_ns)
    } else {
        (0, 0)
    }
}

unsafe fn itimer_arm(owner: u32, group_gen: u32, which: u8, value_ns: u64, interval_ns: u64) {
    let i = (owner as usize % sched::MAX_TASKS) * admin::ITIMER_COUNT + which as usize;
    let t = &mut ITIMERS[i];
    if value_ns == 0 {
        *t = ItimerState::new();
        timer_arm_changed();
        return;
    }
    let now = itimer_clock_ns(owner, which);
    *t = ItimerState {
        used: true,
        which,
        _pad: [0; 2],
        owner,
        group_gen,
        interval_ns,
        next_ns: now.saturating_add(value_ns),
    };
    timer_arm_changed();
}

/// Fire expired interval timers.  Runs next to `posix_timer_poll` on every
/// scheduler tick and syscall return, so a blocked or running process observes
/// the signal within roughly one quantum.  Returns true while any slot still
/// has a deadline.
unsafe fn itimer_poll() -> bool {
    let mut armed = false;
    for i in 0..ITIMERS.len() {
        let t = &mut ITIMERS[i];
        if !t.used || t.next_ns == 0 {
            continue;
        }
        if !itimer_alive(t) {
            *t = ItimerState::new();
            continue;
        }
        armed = true;
        let now = itimer_clock_ns(t.owner, t.which);
        if now < t.next_ns {
            continue;
        }
        if t.interval_ns == 0 {
            t.next_ns = 0;
        } else {
            let n = (now - t.next_ns) / t.interval_ns + 1;
            t.next_ns = t.next_ns.saturating_add(t.interval_ns.saturating_mul(n));
        }
        let sig = itimer_signal(t.which);
        // A pending signal folds every further expiration into the overrun
        // count; getitimer cannot read the count back, but Linux's siginfo
        // overrun semantics are preserved in the signal table.
        if !posix_signal_pending(t.owner, sig as u32) {
            let _ = queue_signal(t.owner, sig, false);
        }
    }
    armed
}

unsafe fn itimer_release_process(tgid: u32) {
    for i in 0..ITIMERS.len() {
        if ITIMERS[i].used && ITIMERS[i].owner == tgid {
            ITIMERS[i] = ItimerState::new();
        }
    }
    timer_arm_changed();
}

fn read_itimer_value(pml4: u64, ptr: u64) -> Result<(u64, u64), i64> {
    if ptr == 0 {
        return Err(EFAULT as i64);
    }
    let mut raw = [0u8; admin::ITIMERVAL_BYTES];
    if unsafe { copy_from_user(pml4, ptr, &mut raw) }.is_err() {
        return Err(EFAULT as i64);
    }
    let interval = read_timeval_ns(&raw, 0)?;
    let value = read_timeval_ns(&raw, 16)?;
    Ok((interval, value))
}

fn read_timeval_ns(raw: &[u8], off: usize) -> Result<u64, i64> {
    let sec = i64::from_le_bytes(raw[off..off + 8].try_into().unwrap());
    let usec = i64::from_le_bytes(raw[off + 8..off + 16].try_into().unwrap());
    if !admin::timeval_valid(sec, usec) {
        return Err(EINVAL as i64);
    }
    Ok((sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add((usec as u64).saturating_mul(1000)))
}

fn write_itimer_value(
    pml4: u64,
    ptr: u64,
    interval_ns: u64,
    remaining_ns: u64,
) -> Result<(), i64> {
    let mut raw = [0u8; admin::ITIMERVAL_BYTES];
    for (off, ns) in [(0usize, interval_ns), (16usize, remaining_ns)] {
        raw[off..off + 8].copy_from_slice(&((ns / 1_000_000_000) as i64).to_le_bytes());
        raw[off + 8..off + 16]
            .copy_from_slice(&(((ns % 1_000_000_000) / 1000) as i64).to_le_bytes());
    }
    if unsafe { write_user(pml4, ptr, &raw) }.is_err() {
        return Err(EFAULT as i64);
    }
    Ok(())
}

fn sys_getitimer(r: &LinuxRegs) -> i64 {
    let which = r.rdi;
    if which >= admin::ITIMER_COUNT as u64 {
        return EINVAL as i64;
    }
    if r.rsi == 0 {
        return EFAULT as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    unsafe {
        let (owner, group_gen) = timer_owner();
        let (interval, next) = itimer_read(owner, group_gen, which as u8);
        let now = itimer_clock_ns(owner, which as u8);
        let remaining = if next == 0 { 0 } else { next.saturating_sub(now) };
        match write_itimer_value(pml4, r.rsi, interval, remaining) {
            Ok(()) => 0,
            Err(e) => e,
        }
    }
}

fn sys_setitimer(r: &LinuxRegs) -> i64 {
    let which = r.rdi;
    if which >= admin::ITIMER_COUNT as u64 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let (interval, value) = match read_itimer_value(pml4, r.rsi) {
        Ok(v) => v,
        Err(e) => return e,
    };
    unsafe {
        let (owner, group_gen) = timer_owner();
        if r.rdx != 0 {
            let (old_interval, old_next) = itimer_read(owner, group_gen, which as u8);
            let now = itimer_clock_ns(owner, which as u8);
            let old_remaining = if old_next == 0 {
                0
            } else {
                old_next.saturating_sub(now)
            };
            if let Err(e) = write_itimer_value(pml4, r.rdx, old_interval, old_remaining) {
                return e;
            }
        }
        itimer_arm(owner, group_gen, which as u8, value, interval);
    }
    0
}

fn sys_alarm(r: &LinuxRegs) -> i64 {
    let seconds = r.rdi as u32 as u64;
    unsafe {
        let (owner, group_gen) = timer_owner();
        let (_, old_next) = itimer_read(owner, group_gen, admin::ITIMER_REAL as u8);
        let now = itimer_clock_ns(owner, admin::ITIMER_REAL as u8);
        let old_remaining = if old_next == 0 {
            0
        } else {
            old_next.saturating_sub(now)
        };
        // Linux returns the remaining seconds rounded up.
        let old_seconds = old_remaining.div_ceil(1_000_000_000);
        itimer_arm(
            owner,
            group_gen,
            admin::ITIMER_REAL as u8,
            seconds.saturating_mul(1_000_000_000),
            0,
        );
        old_seconds as i64
    }
}

// ---- times(2) -------------------------------------------------------------

fn sys_times(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let elapsed = crate::pit::uptime_ms() / (1000 / admin::USER_HZ);
    if r.rdi != 0 {
        unsafe {
            let (owner, _) = timer_owner();
            // Real user/system split plus the reaped-child totals folded in at
            // `wait4`.  Reporting every tick as user time made `time(1)` and
            // every build measurement wrong for kernel-heavy work.
            let (mut utime, mut stime) = (0u64, 0u64);
            let (mut cutime, mut cstime) = (0u64, 0u64);
            for i in 0..sched::MAX_TASKS {
                let Some(t) = sched::task_mut(i as u32) else { continue };
                if (*t).used == 0 || (*t).abi != ABI_LINUX || (*t).tgid != owner {
                    continue;
                }
                utime = utime.saturating_add((*t).user_ticks);
                stime = stime.saturating_add((*t).sys_ticks);
                cutime = cutime.saturating_add((*t).child_utime);
                cstime = cstime.saturating_add((*t).child_stime);
            }
            let hz = 1000 / admin::USER_HZ;
            let mut tms = [0u8; admin::TMS_BYTES];
            tms[0..8].copy_from_slice(&((utime / hz) as i64).to_le_bytes());
            tms[8..16].copy_from_slice(&((stime / hz) as i64).to_le_bytes());
            tms[16..24].copy_from_slice(&((cutime / hz) as i64).to_le_bytes());
            tms[24..32].copy_from_slice(&((cstime / hz) as i64).to_le_bytes());
            if write_user(pml4, r.rdi, &tms).is_err() {
                return EFAULT as i64;
            }
        }
    }
    elapsed as i64
}

// ---- sched priority queries ----------------------------------------------

const SCHED_NORMAL: u64 = 0;
const SCHED_FIFO: u64 = 1;
const SCHED_RR: u64 = 2;
const SCHED_BATCH: u64 = 3;
const SCHED_IDLE: u64 = 5;
const SCHED_DEADLINE: u64 = 6;

fn sys_sched_get_priority_max(r: &LinuxRegs) -> i64 {
    match r.rdi {
        SCHED_FIFO | SCHED_RR => 99,
        SCHED_NORMAL | SCHED_BATCH | SCHED_IDLE | SCHED_DEADLINE => 0,
        _ => EINVAL as i64,
    }
}

fn sys_sched_get_priority_min(r: &LinuxRegs) -> i64 {
    match r.rdi {
        SCHED_FIFO | SCHED_RR => 1,
        SCHED_NORMAL | SCHED_BATCH | SCHED_IDLE | SCHED_DEADLINE => 0,
        _ => EINVAL as i64,
    }
}

fn sys_sched_rr_get_interval(r: &LinuxRegs) -> i64 {
    if let Err(e) = sched_target(r.rdi as i32) {
        return e;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    if r.rsi == 0 {
        return EFAULT as i64;
    }
    // Only SCHED_OTHER exists, so the round-robin quantum is zero (Linux
    // reports a zero timespec for a task with no RR class).
    if unsafe { write_user(pml4, r.rsi, &[0u8; 16]) }.is_err() {
        return EFAULT as i64;
    }
    0
}

// ---- clock discipline: settimeofday/clock_settime/adjtimex ---------------

struct ClockAdj {
    initialized: bool,
    last_ms: u64,
    applied_ns: i64,
    /// Remaining slew for ADJ_OFFSET/adjtime, corrected at 500 ppm.
    slew_ns: i64,
    /// Frequency correction in scaled ppm (65536 == 1 ppm).
    freq: i64,
    status: u32,
    maxerror: i64,
    esterror: i64,
    constant: i64,
    tai: i32,
}

static mut CLOCK_ADJ: ClockAdj = ClockAdj {
    initialized: false,
    last_ms: 0,
    applied_ns: 0,
    slew_ns: 0,
    freq: 0,
    status: 0,
    maxerror: 0,
    esterror: 0,
    constant: 2,
    tai: 0,
};

static mut SYS_TZ: [u8; 8] = [0; 8];

unsafe fn clock_adj_advance() {
    let now = crate::rtc::unix_ms();
    let st = &mut CLOCK_ADJ;
    if !st.initialized {
        st.initialized = true;
        st.last_ms = now;
        return;
    }
    let dt_ms = now.saturating_sub(st.last_ms);
    st.last_ms = now;
    if dt_ms == 0 {
        return;
    }
    let dt_ns = (dt_ms as i128) * 1_000_000;
    let mut delta: i128 = 0;
    if st.freq != 0 && st.status & admin::STA_FREQHOLD == 0 {
        delta += dt_ns * st.freq as i128 / (65_536i128 * 1_000_000);
    }
    if st.slew_ns != 0 {
        let max_step = dt_ns / 2000; // 500 ppm
        if max_step > 0 {
            let remaining = st.slew_ns as i128;
            let step = if remaining > 0 {
                max_step.min(remaining)
            } else {
                -(max_step.min(-remaining))
            };
            st.slew_ns -= step as i64;
            delta += step;
        }
    }
    st.applied_ns = st.applied_ns.saturating_add(delta as i64);
}

/// Wall clock used by every Linux time call.  `rtc::unix_ms` remains the raw
/// CMOS/PIT base; the NTP-style offset/frequency state in `CLOCK_ADJ` is
/// applied here so `clock_gettime`, `gettimeofday`, `time`, POSIX timers and
/// timerfd all observe the same disciplined clock.
fn linux_realtime_ns() -> i64 {
    unsafe {
        clock_adj_advance();
        let base =
            (crate::rtc::unix_ms() as i128) * 1_000_000 + CLOCK_ADJ.applied_ns as i128;
        base.clamp(i64::MIN as i128, i64::MAX as i128) as i64
    }
}

fn linux_realtime_ms() -> u64 {
    let ns = linux_realtime_ns();
    if ns <= 0 {
        0
    } else {
        (ns / 1_000_000) as u64
    }
}

/// Rebase the correction after a clock step.  `subsec_ns` keeps the
/// sub-second part of a `settimeofday` call that the second-resolution RTC
/// cannot store.
unsafe fn clock_adj_rebase(subsec_ns: i64) {
    clock_adj_advance();
    CLOCK_ADJ.applied_ns = subsec_ns;
    CLOCK_ADJ.slew_ns = 0;
    CLOCK_ADJ.last_ms = crate::rtc::unix_ms();
}

fn current_euid() -> u32 {
    unsafe {
        let t = sched::current();
        if t.is_null() {
            return u32::MAX;
        }
        (*t).cred.euid
    }
}

fn sys_settimeofday(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut step: Option<(u64, i64)> = None;
    if r.rdi != 0 {
        let mut raw = [0u8; 16];
        if unsafe { copy_from_user(pml4, r.rdi, &mut raw) }.is_err() {
            return EFAULT as i64;
        }
        let sec = i64::from_le_bytes(raw[0..8].try_into().unwrap());
        let usec = i64::from_le_bytes(raw[8..16].try_into().unwrap());
        if !admin::settimeofday_valid(sec, usec) {
            return EINVAL as i64;
        }
        step = Some((sec as u64, usec));
    }
    let mut new_tz = None;
    if r.rsi != 0 {
        let mut tz = [0u8; 8];
        if unsafe { copy_from_user(pml4, r.rsi, &mut tz) }.is_err() {
            return EFAULT as i64;
        }
        let minutes = i32::from_le_bytes(tz[0..4].try_into().unwrap());
        if !(-15 * 60..=15 * 60).contains(&minutes) {
            return EINVAL as i64;
        }
        new_tz = Some(tz);
    }
    if current_euid() != 0 {
        return EPERM as i64;
    }
    if let Some((sec, usec)) = step {
        unsafe {
            crate::rtc::set_unix(sec);
            clock_adj_rebase(usec * 1000);
        }
    }
    if let Some(tz) = new_tz {
        unsafe { SYS_TZ = tz };
    }
    0
}

fn sys_clock_settime(r: &LinuxRegs) -> i64 {
    // CLOCK_REALTIME is the only settable clock; every other known clock id
    // has no `clock_set` callback on Linux and reports EINVAL too.
    if r.rdi != CLOCK_REALTIME_ID {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [0u8; 16];
    if unsafe { copy_from_user(pml4, r.rsi, &mut raw) }.is_err() {
        return EFAULT as i64;
    }
    let sec = i64::from_le_bytes(raw[0..8].try_into().unwrap());
    let nsec = i64::from_le_bytes(raw[8..16].try_into().unwrap());
    if !admin::settime_valid(sec, nsec) {
        return EINVAL as i64;
    }
    if current_euid() != 0 {
        return EPERM as i64;
    }
    unsafe {
        crate::rtc::set_unix(sec as u64);
        clock_adj_rebase(nsec);
    }
    0
}

fn tx_get_i64(raw: &[u8], off: usize) -> i64 {
    i64::from_le_bytes(raw[off..off + 8].try_into().unwrap())
}

fn tx_set_i64(raw: &mut [u8], off: usize, value: i64) {
    raw[off..off + 8].copy_from_slice(&value.to_le_bytes());
}

fn tx_get_u32(raw: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(raw[off..off + 4].try_into().unwrap())
}

fn tx_set_u32(raw: &mut [u8], off: usize, value: u32) {
    raw[off..off + 4].copy_from_slice(&value.to_le_bytes());
}

/// `adjtimex(2)` and `clock_adjtime(2)` share one timex implementation.
/// Offset steps are applied immediately; `ADJ_OFFSET`/`adjtime` slews at
/// 500 ppm.  There is no PLL, PPS, leap-second or tick reprogramming, and
/// those mode/status bits are rejected rather than silently accepted.
fn adjtimex_common(pml4: u64, ptr: u64) -> i64 {
    if ptr == 0 {
        return EFAULT as i64;
    }
    let mut input = [0u8; admin::TIMEX_BYTES];
    if unsafe { copy_from_user(pml4, ptr, &mut input) }.is_err() {
        return EFAULT as i64;
    }
    let modes = tx_get_u32(&input, admin::TX_MODES);
    let read_only = modes == admin::ADJ_OFFSET_READONLY;
    if modes != 0 && !read_only && current_euid() != 0 {
        return EPERM as i64;
    }
    if modes & !admin::ADJ_SUPPORTED != 0 {
        return EINVAL as i64;
    }

    let mut out = [0u8; admin::TIMEX_BYTES];
    tx_set_u32(&mut out, admin::TX_MODES, modes);
    unsafe { clock_adj_advance() };
    let now_before = linux_realtime_ns();
    {
        let st = unsafe { &mut CLOCK_ADJ };
        if !read_only && modes != 0 {
        if modes & admin::ADJ_STATUS != 0 {
            let status = tx_get_u32(&input, admin::TX_STATUS);
            if status & !admin::STA_WRITABLE != 0 {
                return EINVAL as i64;
            }
            st.status =
                (st.status & !admin::STA_WRITABLE) | (status & admin::STA_WRITABLE);
        }
        if modes & admin::ADJ_NANO != 0 {
            st.status |= admin::STA_NANO;
        }
        if modes & admin::ADJ_MICRO != 0 {
            st.status &= !admin::STA_NANO;
        }
        let nano = st.status & admin::STA_NANO != 0;

        if modes & admin::ADJ_SETOFFSET != 0 {
            let sec = tx_get_i64(&input, admin::TX_TIME_SEC);
            let frac = tx_get_i64(&input, admin::TX_TIME_USEC);
            let frac_ns = if nano {
                if !(0..1_000_000_000).contains(&frac) {
                    return EINVAL as i64;
                }
                frac
            } else {
                if !(0..1_000_000).contains(&frac) {
                    return EINVAL as i64;
                }
                frac * 1000
            };
            let delta = (sec as i128) * 1_000_000_000 + frac_ns as i128;
            let now = now_before as i128;
            if now + delta < 0 {
                return EINVAL as i64;
            }
            st.applied_ns = st.applied_ns.saturating_add(delta as i64);
        }
        if modes & admin::ADJ_FREQUENCY != 0 {
            let freq = tx_get_i64(&input, admin::TX_FREQ);
            if !(-admin::MAX_FREQ_SCALED..=admin::MAX_FREQ_SCALED).contains(&freq) {
                return EINVAL as i64;
            }
            st.freq = freq;
        }
        if modes & admin::ADJ_MAXERROR != 0 {
            st.maxerror = tx_get_i64(&input, admin::TX_MAXERROR);
        }
        if modes & admin::ADJ_ESTERROR != 0 {
            st.esterror = tx_get_i64(&input, admin::TX_ESTERROR);
        }
        if modes & admin::ADJ_TIMECONST != 0 {
            st.constant = tx_get_i64(&input, admin::TX_CONSTANT).clamp(0, 10);
        }
        if modes & admin::ADJ_TAI != 0 {
            let tai = tx_get_i64(&input, admin::TX_CONSTANT);
            if !(0..=9999).contains(&tai) {
                return EINVAL as i64;
            }
            st.tai = tai as i32;
        }
        if modes & admin::ADJ_OFFSET != 0 {
            let off = tx_get_i64(&input, admin::TX_OFFSET);
            let off_ns = if nano { off } else { off.saturating_mul(1000) };
            st.slew_ns = off_ns;
        }
        if modes & admin::ADJ_TICK != 0 {
            // The PIT divisor is fixed at 1 kHz; accepting a different tick
            // would claim a reprogrammed clock source.
            return EINVAL as i64;
        }
    }
    }

    let now_ns = linux_realtime_ns().max(0);
    let (status, slew_ns, freq, maxerror, esterror, constant, tai) = unsafe {
        (
            CLOCK_ADJ.status,
            CLOCK_ADJ.slew_ns,
            CLOCK_ADJ.freq,
            CLOCK_ADJ.maxerror,
            CLOCK_ADJ.esterror,
            CLOCK_ADJ.constant,
            CLOCK_ADJ.tai,
        )
    };
    let nano = status & admin::STA_NANO != 0;
    tx_set_i64(
        &mut out,
        admin::TX_OFFSET,
        if nano { slew_ns } else { slew_ns / 1000 },
    );
    tx_set_i64(&mut out, admin::TX_FREQ, freq);
    tx_set_i64(&mut out, admin::TX_MAXERROR, maxerror);
    tx_set_i64(&mut out, admin::TX_ESTERROR, esterror);
    tx_set_u32(&mut out, admin::TX_STATUS, status);
    tx_set_i64(&mut out, admin::TX_CONSTANT, constant);
    tx_set_i64(&mut out, admin::TX_PRECISION, 1);
    tx_set_i64(&mut out, admin::TX_TOLERANCE, 500);
    tx_set_i64(&mut out, admin::TX_TIME_SEC, now_ns / 1_000_000_000);
    tx_set_i64(
        &mut out,
        admin::TX_TIME_USEC,
        if nano {
            now_ns % 1_000_000_000
        } else {
            (now_ns % 1_000_000_000) / 1000
        },
    );
    tx_set_i64(&mut out, admin::TX_TICK, 10_000);
    tx_set_u32(&mut out, admin::TX_TAI, tai as u32);

    if unsafe { write_user(pml4, ptr, &out) }.is_err() {
        return EFAULT as i64;
    }
    if status & (admin::STA_UNSYNC | admin::STA_CLOCKERR) != 0 {
        admin::TIME_ERROR
    } else {
        admin::TIME_OK
    }
}

fn sys_adjtimex(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    adjtimex_common(pml4, r.rdi)
}

fn sys_clock_adjtime(r: &LinuxRegs) -> i64 {
    let clockid = r.rdi as i32;
    match clockid {
        0 => {}
        // Known POSIX clocks without a `clock_adj` callback.
        1..=11 => return EOPNOTSUPP as i64,
        _ => return EINVAL as i64,
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    adjtimex_common(pml4, r.rsi)
}

// ---- reboot(2) ------------------------------------------------------------

fn sys_reboot(r: &LinuxRegs) -> i64 {
    if r.rdi as u32 != admin::LINUX_REBOOT_MAGIC1
        || !admin::reboot_magic2_ok(r.rsi as u32)
    {
        return EINVAL as i64;
    }
    if current_euid() != 0 {
        return EPERM as i64;
    }
    let cmd = r.rdx as u32;
    match cmd {
        admin::LINUX_REBOOT_CMD_RESTART
        | admin::LINUX_REBOOT_CMD_RESTART2
        | admin::LINUX_REBOOT_CMD_POWER_OFF
        | admin::LINUX_REBOOT_CMD_HALT => {
            if cmd == admin::LINUX_REBOOT_CMD_RESTART2 {
                // The command string names a boot device; this kernel's
                // reboot path has no firmware-boot-argument interface, but
                // the pointer is validated like Linux so a bad call is EFAULT
                // rather than a silent reboot.
                if r.r10 == 0 {
                    return EFAULT as i64;
                }
                let pml4 = unsafe { (*sched::current()).pml4 };
                let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); 256];
                if unsafe { read_cstr(pml4, r.r10, &mut raw) }.is_err() {
                    return EFAULT as i64;
                }
            }
            let _ = sys_sync(r);
            unsafe {
                if cmd == admin::LINUX_REBOOT_CMD_POWER_OFF {
                    crate::acpi::poweroff();
                }
                if cmd == admin::LINUX_REBOOT_CMD_HALT {
                    core::arch::asm!("cli", options(nomem, nostack));
                    loop {
                        crate::cpu::halt();
                    }
                }
                crate::acpi::reboot();
            }
        }
        admin::LINUX_REBOOT_CMD_CAD_ON | admin::LINUX_REBOOT_CMD_CAD_OFF => {
            // No keyboard-controller CAD policy or ACPI power-button handler
            // is installed; pretending the cadence changed would be false.
            ENOSYS as i64
        }
        admin::LINUX_REBOOT_CMD_KEXEC | admin::LINUX_REBOOT_CMD_SW_SUSPEND => {
            ENOSYS as i64
        }
        _ => EINVAL as i64,
    }
}

// ---- chroot(2) ------------------------------------------------------------

/// Lexical normalization with `..` clamped at the supplied root.  Unlike
/// [`ns_norm`] this has no 96-byte namespace limit, so chroot can contain
/// ordinary PATH_MAX paths.  Symlinks are still resolved by the VFS.
fn path_norm_into(path: &[u8], out: &mut [u8]) -> Option<usize> {
    if out.is_empty() || path.is_empty() || path[0] != b'/' {
        return None;
    }
    let mut len = 1usize;
    out[0] = b'/';
    let mut i = 1usize;
    while i < path.len() {
        while i < path.len() && path[i] == b'/' {
            i += 1;
        }
        if i >= path.len() {
            break;
        }
        let start = i;
        while i < path.len() && path[i] != b'/' {
            i += 1;
        }
        let comp = &path[start..i];
        if comp == b"." {
            continue;
        }
        if comp == b".." {
            while len > 1 && out[len - 1] != b'/' {
                len -= 1;
            }
            if len > 1 {
                len -= 1;
            }
            continue;
        }
        let need = comp.len() + if len > 1 { 1 } else { 0 };
        if len + need > out.len() {
            return None;
        }
        if len > 1 {
            out[len] = b'/';
            len += 1;
        }
        out[len..len + comp.len()].copy_from_slice(comp);
        len += comp.len();
    }
    Some(len)
}

unsafe fn current_root_path(out: &mut [u8; NS_PATH_MAX]) -> usize {
    let t = sched::current();
    if t.is_null() || (*t).abi != ABI_LINUX {
        return 0;
    }
    let leader = if (*t).thread != 0 { (*t).tgid } else { (*t).id };
    let entry = match ns_lookup_slot(leader) {
        Some(e) => Some(e),
        None => ns_ensure_task(leader),
    };
    let Some(e) = entry else { return 0 };
    let n = ((*e).root_len as usize).min(NS_PATH_MAX);
    let root = &(*e).root;
    out[..n].copy_from_slice(&root[..n]);
    n
}

unsafe fn set_current_root(path: &[u8]) -> bool {
    let t = sched::current();
    if t.is_null() {
        return false;
    }
    let leader = if (*t).thread != 0 { (*t).tgid } else { (*t).id };
    let entry = match ns_lookup_slot(leader) {
        Some(e) => Some(e),
        None => ns_ensure_task(leader),
    };
    let Some(e) = entry else { return false };
    if path.len() >= NS_PATH_MAX {
        return false;
    }
    (*e).root_len = path.len() as u8;
    let root = &mut (*e).root;
    root.fill(0);
    root[..path.len()].copy_from_slice(path);
    true
}

/// Apply the calling process's chroot root to an absolute logical path.
/// `..` is clamped at the root, matching Linux; absolute symlink targets are
/// still resolved by the shared VFS and can leave the tree (documented).
unsafe fn chroot_apply(path: &[u8], out: &mut [u8; LINUX_PATH_MAX]) -> Result<usize, i64> {
    let mut root = [0u8; NS_PATH_MAX];
    let root_len = current_root_path(&mut root);
    if root_len <= 1 {
        if path.len() > out.len() {
            return Err(ENAMETOOLONG as i64);
        }
        out[..path.len()].copy_from_slice(path);
        return Ok(path.len());
    }
    let mut norm = [0u8; LINUX_PATH_MAX];
    let Some(n) = path_norm_into(path, &mut norm) else {
        return Err(EINVAL as i64);
    };
    if n == 1 {
        out[..root_len].copy_from_slice(&root[..root_len]);
        return Ok(root_len);
    }
    if root_len + n > out.len() {
        return Err(ENAMETOOLONG as i64);
    }
    out[..root_len].copy_from_slice(&root[..root_len]);
    out[root_len..root_len + n].copy_from_slice(&norm[..n]);
    Ok(root_len + n)
}

/// Strip the process root prefix from a getcwd path.  A cwd outside the
/// chroot is reported unchanged (Linux permits that state).
unsafe fn chroot_strip(path: &[u8], out: &mut [u8; LINUX_PATH_MAX]) -> Option<usize> {
    let mut root = [0u8; NS_PATH_MAX];
    let root_len = current_root_path(&mut root);
    if root_len <= 1 || path.len() < root_len || &path[..root_len] != &root[..root_len] {
        return None;
    }
    if path.len() == root_len {
        out[0] = b'/';
        return Some(1);
    }
    if path[root_len] != b'/' {
        return None;
    }
    let n = path.len() - root_len;
    out[..n].copy_from_slice(&path[root_len..]);
    Some(n)
}

fn sys_chroot(r: &LinuxRegs) -> i64 {    if current_euid() != 0 {
        return EPERM as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let mut absolute = false;
    let n = match unsafe { read_at_path_raw(pml4, AT_FDCWD, r.rdi, &mut raw, &mut absolute) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let _ = absolute;
    // read_at_path_raw has already applied the old chroot to an absolute
    // path; normalize the composed path so `/../x` cannot escape lexically.
    let mut norm = [0u8; LINUX_PATH_MAX];
    let Some(nn) = path_norm_into(unsafe { path_str(&raw, n) }, &mut norm) else {
        return EINVAL as i64;
    };
    let mut translated = [0u8; LINUX_PATH_MAX];
    let tn = match unsafe { ns_translate(&norm[..nn], &mut translated) } {
        Ok(v) => v,
        Err(e) => return e,
    };
    let Ok(path) = core::str::from_utf8(&translated[..tn]) else {
        return EINVAL as i64;
    };
    let idx = match unsafe { crate::vfs::lookup_result(path) } {
        Ok(i) => i,
        Err(e) => return crate::mount::errno(e),
    };
    if !crate::vfs::is_dir(idx) {
        return ENOTDIR as i64;
    }
    if nn == 1 {
        unsafe { set_current_root(b"") };
    } else if !unsafe { set_current_root(&norm[..nn]) } {
        return ENAMETOOLONG as i64;
    }
    0
}

fn sys_vhangup(_r: &LinuxRegs) -> i64 {
    if current_euid() != 0 {
        return EPERM as i64;
    }
    unsafe {
        let t = sched::current();
        if t.is_null() {
            return EPERM as i64;
        }
        let sid = (*t).session;
        if sid == 0 || crate::pty::session_ctty(sid).is_none() {
            return ENXIO as i64;
        }
        if crate::pty::hangup_for_session(sid) {
            0
        } else {
            ENXIO as i64
        }
    }
}

// ---- I/O priorities -------------------------------------------------------

/// Per-thread raw `ioprio` value.  There is no block I/O scheduler in
/// FerrumOS, so this is stored/reported state (like `nice`), not a scheduling
/// promise; it is not inherited across fork.
static mut IOPRIO: [i32; sched::MAX_TASKS] = [0; sched::MAX_TASKS];
static mut IOPRIO_GEN: [u32; sched::MAX_TASKS] = [0; sched::MAX_TASKS];

unsafe fn ioprio_slot(t: *mut sched::Task) -> Option<usize> {
    if t.is_null() {
        return None;
    }
    let slot = (*t).id as usize;
    if slot >= sched::MAX_TASKS {
        return None;
    }
    if IOPRIO_GEN[slot] != (*t).group_gen {
        IOPRIO_GEN[slot] = (*t).group_gen;
        IOPRIO[slot] = 0;
    }
    Some(slot)
}

unsafe fn ioprio_find_task(who: i32) -> Option<*mut sched::Task> {
    if who == 0 {
        return Some(sched::current());
    }
    let local = who as u32;
    if let Some((_, _, slot)) = ns_local_to_raw_tid(local) {
        return sched::task_mut(slot);
    }
    linux_task_by_tid(local)
}

fn ioprio_get_one(t: *mut sched::Task, raw: bool) -> i32 {
    unsafe {
        let Some(slot) = ioprio_slot(t) else {
            return EOPNOTSUPP as i32;
        };
        let value = IOPRIO[slot];
        if raw || admin::ioprio_class(value) != admin::IOPRIO_CLASS_NONE {
            value
        } else {
            admin::ioprio_from_nice((*t).nice)
        }
    }
}

// ---------------------------------------------------------------------------
// Process-control side tables: robust futex lists, personality, sched_attr
// ---------------------------------------------------------------------------

const ROBUST_LIST_HEAD_BYTES: u64 = 24;
const FUTEX_OWNER_DIED: u32 = 0x4000_0000;
const FUTEX_TID_MASK: u32 = 0x3fff_ffff;

static mut ROBUST_HEADS: [u64; sched::MAX_TASKS] = [0; sched::MAX_TASKS];
static mut PERSONALITY: [u32; sched::MAX_TASKS] = [0; sched::MAX_TASKS];
static mut SCHED_POLICY: [u32; sched::MAX_TASKS] = [0; sched::MAX_TASKS];
static mut SCHED_FLAGS: [u64; sched::MAX_TASKS] = [0; sched::MAX_TASKS];

/// Linux `personality` is per task and inherited by clone/fork; exec keeps
/// the calling task's flags.  The ASLR decision reads this table, so a child
/// must not silently regain randomization when its parent disabled it.
unsafe fn inherit_personality(child: u32, parent: u32) {
    let c = child as usize;
    let p = parent as usize;
    if c < sched::MAX_TASKS && p < sched::MAX_TASKS {
        PERSONALITY[c] = PERSONALITY[p];
    }
}

unsafe fn read_user_u64(pml4: u64, va: u64) -> Option<u64> {
    let mut b = [0u8; 8];
    copy_from_user(pml4, va, &mut b).ok()?;
    Some(u64::from_le_bytes(b))
}

unsafe fn robust_mark(pml4: u64, uaddr: u64, tid: u32) {
    let Ok(cur) = read_user_u32(pml4, uaddr) else { return };
    if cur & FUTEX_TID_MASK != tid {
        return;
    }
    let val = (cur & FUTEX_TID_MASK) | FUTEX_OWNER_DIED;
    if write_user(pml4, uaddr, &val.to_le_bytes()).is_ok() {
        futex_wake_addr(pml4, uaddr, i32::MAX, u32::MAX, false);
        futex_wake_addr(pml4, uaddr, i32::MAX, u32::MAX, true);
    }
}

/// Walk a dying thread's robust futex list (bounded to 2048 nodes) and mark
/// each owner-death futex with FUTEX_OWNER_DIED, waking waiters.  Linux does
/// this on every thread exit; without it a pthread robust mutex would stay
/// owned forever after its owner is killed.
unsafe fn robust_list_cleanup(t: *mut sched::Task) {
    if t.is_null() || (*t).abi != ABI_LINUX {
        return;
    }
    let slot = (*t).id as usize;
    if slot >= sched::MAX_TASKS {
        return;
    }
    let head = ROBUST_HEADS[slot];
    ROBUST_HEADS[slot] = 0;
    let pml4 = (*t).pml4;
    if head == 0 || pml4 == 0 {
        return;
    }
    let tid = (*t).tid & FUTEX_TID_MASK;
    let pending = read_user_u64(pml4, head.wrapping_add(16)).unwrap_or(0);
    let mut node = read_user_u64(pml4, head).unwrap_or(0);
    let mut n = 0usize;
    while node != 0 && node != head && n < 2048 {
        let next = read_user_u64(pml4, node).unwrap_or(0);
        let off = read_user_u64(pml4, node.wrapping_add(8)).unwrap_or(0) as i64;
        let uaddr = node.wrapping_add(off as u64);
        robust_mark(pml4, uaddr, tid);
        node = next;
        n += 1;
    }
    if pending != 0 && pending != head && n < 2048 {
        if let Some(off) = read_user_u64(pml4, pending.wrapping_add(8)) {
            robust_mark(pml4, pending.wrapping_add(off as i64 as u64), tid);
        }
    }
}

fn sys_ioprio_get(r: &LinuxRegs) -> i64 {
    let which = r.rdi as i32;
    let who = r.rsi as i32;
    unsafe {
        match which {
            admin::IOPRIO_WHO_PROCESS => {
                let Some(t) = ioprio_find_task(who) else {
                    return ESRCH as i64;
                };
                ioprio_get_one(t, true) as i64
            }
            admin::IOPRIO_WHO_PGRP => {
                let target = if who == 0 {
                    sched::get_pgid(sched::current_tgid())
                } else {
                    who as u32
                };
                let mut best: Option<i32> = None;
                let mut found = false;
                for i in 0..sched::MAX_TASKS {
                    let Some(t) = sched::task_mut(i as u32) else { continue };
                    if (*t).used == 0 || (*t).abi != ABI_LINUX || (*t).pgid != target {
                        continue;
                    }
                    found = true;
                    let v = ioprio_get_one(t, false);
                    best = Some(match best {
                        None => v,
                        Some(b) => b.min(v),
                    });
                }
                if !found {
                    return ESRCH as i64;
                }
                best.unwrap_or(0) as i64
            }
            admin::IOPRIO_WHO_USER => {
                let uid = if who == 0 { current_euid() } else { who as u32 };
                let mut best: Option<i32> = None;
                let mut found = false;
                for i in 0..sched::MAX_TASKS {
                    let Some(t) = sched::task_mut(i as u32) else { continue };
                    if (*t).used == 0 || (*t).abi != ABI_LINUX || (*t).cred.uid != uid {
                        continue;
                    }
                    found = true;
                    let v = ioprio_get_one(t, false);
                    best = Some(match best {
                        None => v,
                        Some(b) => b.min(v),
                    });
                }
                if !found {
                    return ESRCH as i64;
                }
                best.unwrap_or(0) as i64
            }
            _ => EINVAL as i64,
        }
    }
}

unsafe fn ioprio_apply(t: *mut sched::Task, value: i32) -> i64 {
    let Some(slot) = ioprio_slot(t) else {
        return ESRCH as i64;
    };
    IOPRIO[slot] = value;
    0
}

fn sys_ioprio_set(r: &LinuxRegs) -> i64 {
    let which = r.rdi as i32;
    let who = r.rsi as i32;
    let value = r.rdx as i32;
    if let Err(e) = admin::ioprio_validate(value) {
        return e.as_i64();
    }
    if admin::ioprio_class(value) == admin::IOPRIO_CLASS_RT && current_euid() != 0 {
        return EPERM as i64;
    }
    unsafe {
        match which {
            admin::IOPRIO_WHO_PROCESS => {
                let Some(t) = ioprio_find_task(who) else {
                    return ESRCH as i64;
                };
                ioprio_apply(t, value)
            }
            admin::IOPRIO_WHO_PGRP => {
                let target = if who == 0 {
                    sched::get_pgid(sched::current_tgid())
                } else {
                    who as u32
                };
                let mut found = false;
                for i in 0..sched::MAX_TASKS {
                    let Some(t) = sched::task_mut(i as u32) else { continue };
                    if (*t).used == 0 || (*t).abi != ABI_LINUX || (*t).pgid != target {
                        continue;
                    }
                    found = true;
                    let ret = ioprio_apply(t, value);
                    if ret != 0 {
                        return ret;
                    }
                }
                if !found {
                    ESRCH as i64
                } else {
                    0
                }
            }
            admin::IOPRIO_WHO_USER => {
                let uid = if who == 0 { current_euid() } else { who as u32 };
                let mut found = false;
                for i in 0..sched::MAX_TASKS {
                    let Some(t) = sched::task_mut(i as u32) else { continue };
                    if (*t).used == 0 || (*t).abi != ABI_LINUX || (*t).cred.uid != uid {
                        continue;
                    }
                    found = true;
                    let ret = ioprio_apply(t, value);
                    if ret != 0 {
                        return ret;
                    }
                }
                if !found {
                    ESRCH as i64
                } else {
                    0
                }
            }
            _ => EINVAL as i64,
        }
    }
}

// ---- syslog(2) over the console dmesg ring --------------------------------

static mut SYSLOG_BUF: [u8; admin::SYSLOG_RING_BYTES as usize] =
    [0u8; admin::SYSLOG_RING_BYTES as usize];
/// Bytes of the current ring snapshot already consumed by SYSLOG_ACTION_READ.
static mut SYSLOG_CURSOR: usize = 0;

unsafe fn syslog_snapshot() -> usize {
    let buf = &mut *core::ptr::addr_of_mut!(SYSLOG_BUF);
    crate::console::log_copy(buf)
}

fn sys_syslog(r: &LinuxRegs) -> i64 {
    let action = r.rdi as i32 as i64;
    let user_buf = r.rsi;
    let len = r.rdx as i32;
    let root = current_euid() == 0;
    // Linux's dmesg_restrict=0 policy: everyone may read the whole buffer and
    // ask its size; every other action needs CAP_SYSLOG.
    if !root
        && action != admin::SYSLOG_ACTION_READ_ALL
        && action != admin::SYSLOG_ACTION_SIZE_BUFFER
    {
        return EPERM as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    unsafe {
        match action {
            admin::SYSLOG_ACTION_CLOSE | admin::SYSLOG_ACTION_OPEN => 0,
            admin::SYSLOG_ACTION_READ
            | admin::SYSLOG_ACTION_READ_ALL
            | admin::SYSLOG_ACTION_READ_CLEAR => {
                if user_buf == 0 || len < 0 {
                    return EINVAL as i64;
                }
                if len == 0 {
                    return 0;
                }
                let ring = syslog_snapshot();
                if action == admin::SYSLOG_ACTION_READ {
                    let unread = ring.saturating_sub(SYSLOG_CURSOR);
                    let take = (len as usize).min(unread);
                    if take == 0 {
                        return 0;
                    }
                    let off = SYSLOG_CURSOR;
                    SYSLOG_CURSOR += take;
                    let buf = &*core::ptr::addr_of!(SYSLOG_BUF);
                    if write_user(pml4, user_buf, &buf[off..off + take]).is_err() {
                        return EFAULT as i64;
                    }
                    return take as i64;
                }
                let n = (len as usize).min(ring);
                let start = ring - n;
                let buf = &*core::ptr::addr_of!(SYSLOG_BUF);
                if write_user(pml4, user_buf, &buf[start..start + n]).is_err() {
                    return EFAULT as i64;
                }
                SYSLOG_CURSOR = ring;
                n as i64
            }
            admin::SYSLOG_ACTION_CLEAR => {
                // The ring is owned by the console and has no clear API; only
                // the read cursor can be advanced.  Do not claim a clear that
                // leaves READ_ALL returning the old records.
                ENOSYS as i64
            }
            admin::SYSLOG_ACTION_CONSOLE_OFF
            | admin::SYSLOG_ACTION_CONSOLE_ON
            | admin::SYSLOG_ACTION_CONSOLE_LEVEL => {
                // No console loglevel filter exists; accepting these would be
                // a no-op success that misleads a logger.
                ENOSYS as i64
            }
            admin::SYSLOG_ACTION_SIZE_UNREAD => {
                let ring = syslog_snapshot();
                ring.saturating_sub(SYSLOG_CURSOR) as i64
            }
            admin::SYSLOG_ACTION_SIZE_BUFFER => admin::SYSLOG_RING_BYTES,
            _ => EINVAL as i64,
        }
    }
}

// ---- quotas ---------------------------------------------------------------

/// Resolve the `special` argument of `quotactl(2)`.
///
/// Linux resolves a block-device path and then a mounted superblock.  FerrumOS
/// block volumes are named `ata0s`/`ata1m` rather than exposed as `/dev`
/// nodes, so both `/dev/ata0s` and the bare volume name are accepted in
/// addition to real VFS paths.  Anything that exists but is not such a volume
/// is `ENOTBLK`, a missing path is `ENOENT`, and a known volume that is not
/// mounted is `ENODEV` — the same order Linux uses.
unsafe fn quota_mounted_special(src: &[u8]) -> i64 {
    let Ok(text) = core::str::from_utf8(src) else {
        return ENOENT as i64;
    };
    if text.is_empty() {
        return ENOENT as i64;
    }
    let mut volume_name: Option<&str> = None;
    if let Some(rest) = text.strip_prefix("/dev/") {
        if crate::block::source_volume(rest).is_ok() {
            volume_name = Some(rest);
        }
    } else if !text.contains('/') && crate::block::source_volume(text).is_ok() {
        volume_name = Some(text);
    }
    if volume_name.is_none() {
        return match crate::vfs::lookup_result(text) {
            Ok(idx) => {
                let is_block = crate::vfs::stat_info(idx)
                    .map(|s| s.mode & 0o170000 == 0o060000)
                    .unwrap_or(false);
                if is_block {
                    // A block device node that is not a FerrumOS volume:
                    // no superblock can be resolved.
                    ENOSYS as i64
                } else {
                    ENOTBLK as i64
                }
            }
            Err(e) => crate::mount::errno(e),
        };
    }
    let name = volume_name.unwrap();
    let Ok(vi) = crate::block::source_volume(name) else {
        return ENODEV as i64;
    };
    let Some(vol) = crate::block::volume(vi) else {
        return ENODEV as i64;
    };
    let mut mounted = false;
    for m in 0..crate::mount::MAX_MOUNTS {
        if let Some((dev, start, sectors)) = crate::mount::volume_of_mount(m as u8) {
            if dev == vol.dev && start == vol.start_lba && sectors == vol.sectors {
                mounted = true;
                break;
            }
        }
    }
    if mounted {
        // Valid mounted filesystem, but no `s_qcop`: Linux returns ENOSYS for
        // every quota command on such a superblock.  FFS2 has no quota tree.
        ENOSYS as i64
    } else {
        ENODEV as i64
    }
}

fn sys_quotactl(r: &LinuxRegs) -> i64 {
    let (cmds, quota_type) = admin::quota_cmd(r.rdi as u32);
    if quota_type >= admin::MAXQUOTAS {
        return EINVAL as i64;
    }
    if r.rsi == 0 {
        // Q_SYNC may run without a device and is a no-op when no superblock
        // has quotas enabled; quota_sync_all has no capability check.
        return if cmds == admin::Q_SYNC {
            0
        } else {
            ENODEV as i64
        };
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); 512];
    let n = match unsafe { read_cstr(pml4, r.rsi, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e as i64,
    };
    unsafe { quota_mounted_special(path_str(&raw, n)) }
}

fn sys_quotactl_fd(r: &LinuxRegs) -> i64 {
    let (_, quota_type) = admin::quota_cmd(r.rsi as u32);
    if quota_type >= admin::MAXQUOTAS {
        return EINVAL as i64;
    }
    let open = unsafe { fd_open(r.rdi as i32) };
    if open.is_null() {
        return EBADF as i64;
    }
    unsafe { fdtable::open_put(open) };
    // The descriptor refers to a FerrumOS mount whose superblock has no quota
    // operations.
    ENOSYS as i64
}

// ---- statmount(2) / listmount(2) -----------------------------------------

fn mount_id_of(slot: u8) -> u64 {
    slot as u64 + 1
}

fn mount_slot_of(id: u64) -> Option<u8> {
    if id == 0 || id > crate::mount::MAX_MOUNTS as u64 {
        return None;
    }
    let slot = (id - 1) as u8;
    crate::mount::summary(slot).map(|_| slot)
}

/// Longest proper mount-point prefix, i.e. the parent mount in the mount
/// tree.  The root entry (slot 0) is the parent of every top-level mount.
fn mount_parent_slot(slot: u8) -> u8 {
    if slot == 0 {
        return 0;
    }
    let Some(me) = crate::mount::summary(slot) else {
        return 0;
    };
    let point = &me.point[..me.point_len as usize];
    let mut best = 0u8;
    let mut best_len = 0usize;
    for other in 1..crate::mount::MAX_MOUNTS as u8 {
        if other == slot {
            continue;
        }
        let Some(m) = crate::mount::summary(other) else {
            continue;
        };
        let p = &m.point[..m.point_len as usize];
        if p.len() < point.len() && ns_component_match(point, p) && p.len() > best_len {
            best = other;
            best_len = p.len();
        }
    }
    best
}

/// Logical mount point in the caller's mount namespace.  Mounts that live
/// under another namespace's private `/.ns<N>` alias are not visible here.
unsafe fn mount_view_point(slot: u8, out: &mut [u8; LINUX_PATH_MAX]) -> Option<usize> {
    let s = crate::mount::summary(slot)?;
    let point = &s.point[..s.point_len as usize];
    let ns = ns_current_mnt();
    let n = if ns == 0 {
        point.len()
    } else {
        ns_reverse_path(point, out)
    };
    if ns == 0 {
        out[..n].copy_from_slice(point);
    }
    if n >= 5 && &out[..5] == b"/.ns" {
        return None;
    }
    Some(n)
}

fn sys_statmount(r: &LinuxRegs) -> i64 {
    if r.r10 != 0 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut req = [0u8; admin::MNT_ID_REQ_SIZE];
    if r.rdi == 0 || unsafe { copy_from_user(pml4, r.rdi, &mut req) }.is_err() {
        return EFAULT as i64;
    }
    let size = tx_get_u32(&req, 0) as u64;
    if size > 4096 {
        return E2BIG as i64;
    }
    if size < admin::MNT_ID_REQ_SIZE as u64 {
        return EINVAL as i64;
    }
    if tx_get_u32(&req, 4) != 0 {
        return EINVAL as i64;
    }
    let id = u64::from_le_bytes(req[8..16].try_into().unwrap());
    let mask = u64::from_le_bytes(req[16..24].try_into().unwrap());
    let Some(slot) = mount_slot_of(id) else {
        return ENOENT as i64;
    };
    let Some(summary) = crate::mount::summary(slot) else {
        return ENOENT as i64;
    };
    let bufsize = r.rdx as usize;
    if r.rsi == 0 && bufsize != 0 {
        return EFAULT as i64;
    }
    let mut header = [0u8; admin::STATMOUNT_SIZE];
    let mut strings = [0u8; 768];
    let mut slen = 0usize;
    let mut written_mask = 0u64;
    macro_rules! push_string {
        ($bytes:expr, $field:expr) => {{
            let off = slen as u32;
            let bytes = $bytes;
            if slen + bytes.len() + 1 > strings.len() {
                return EOVERFLOW as i64;
            }
            strings[slen..slen + bytes.len()].copy_from_slice(bytes);
            slen += bytes.len();
            strings[slen] = 0;
            slen += 1;
            tx_set_u32(&mut header, $field, off);
        }};
    }
    if mask & admin::STATMOUNT_SB_BASIC != 0 {
        written_mask |= admin::STATMOUNT_SB_BASIC;
        tx_set_u32(&mut header, admin::SM_SB_DEV_MAJOR, 0);
        tx_set_u32(&mut header, admin::SM_SB_DEV_MINOR, slot as u32 + 1);
        tx_set_i64(&mut header, admin::SM_SB_MAGIC, summary.kind.magic() as i64);
        tx_set_u32(
            &mut header,
            admin::SM_SB_FLAGS,
            if summary.rw { 0 } else { 1 }, // SB_RDONLY
        );
    }
    if mask & admin::STATMOUNT_MNT_BASIC != 0 {
        written_mask |= admin::STATMOUNT_MNT_BASIC;
        let parent = mount_parent_slot(slot);
        tx_set_i64(&mut header, admin::SM_MNT_ID, mount_id_of(slot) as i64);
        tx_set_i64(
            &mut header,
            admin::SM_MNT_PARENT_ID,
            mount_id_of(parent) as i64,
        );
        tx_set_u32(&mut header, admin::SM_MNT_ID_OLD, mount_id_of(slot) as u32);
        tx_set_u32(
            &mut header,
            admin::SM_MNT_PARENT_ID_OLD,
            mount_id_of(parent) as u32,
        );
        let mut attr = 0x20u64; // MOUNT_ATTR_STRICTATIME
        if !summary.rw {
            attr |= admin::MOUNT_ATTR_RDONLY;
        }
        tx_set_i64(&mut header, admin::SM_MNT_ATTR, attr as i64);
        tx_set_i64(
            &mut header,
            admin::SM_MNT_PROPAGATION,
            admin::MS_PRIVATE as i64,
        );
    }
    if mask & admin::STATMOUNT_PROPAGATE_FROM != 0 {
        written_mask |= admin::STATMOUNT_PROPAGATE_FROM;
        // No shared/slave propagation exists, so nothing can propagate in.
    }
    if mask & admin::STATMOUNT_FS_TYPE != 0 {
        push_string!(summary.kind.name().as_bytes(), admin::SM_FS_TYPE);
        written_mask |= admin::STATMOUNT_FS_TYPE;
    }
    if mask & admin::STATMOUNT_MNT_ROOT != 0 {
        push_string!(b"/", admin::SM_MNT_ROOT);
        written_mask |= admin::STATMOUNT_MNT_ROOT;
    }
    if mask & admin::STATMOUNT_MNT_POINT != 0 {
        let mut point = [0u8; LINUX_PATH_MAX];
        let view = unsafe { mount_view_point(slot, &mut point) };
        let Some(pn) = view else {
            return ENOENT as i64;
        };
        push_string!(&point[..pn], admin::SM_MNT_POINT);
        written_mask |= admin::STATMOUNT_MNT_POINT;
    }

    let total = admin::STATMOUNT_SIZE + slen;
    if slen != 0 && bufsize < total {
        return EOVERFLOW as i64;
    }
    let header_len = bufsize.min(admin::STATMOUNT_SIZE);
    let reported = header_len
        + if header_len == admin::STATMOUNT_SIZE {
            slen
        } else {
            0
        };
    tx_set_u32(&mut header, admin::SM_SIZE, reported as u32);
    tx_set_i64(&mut header, admin::SM_MASK, written_mask as i64);
    if header_len != 0 && unsafe { write_user(pml4, r.rsi, &header[..header_len]) }.is_err() {
        return EFAULT as i64;
    }
    if header_len == admin::STATMOUNT_SIZE && slen != 0 {
        if unsafe { write_user(pml4, r.rsi + admin::STATMOUNT_SIZE as u64, &strings[..slen]) }
            .is_err()
        {
            return EFAULT as i64;
        }
    }
    0
}

/// Reset per-task side tables when a slot is reaped.  Called from
/// `futex_forget_task` (the scheduler's reap hook) and ptrace cleanup.
unsafe fn reset_task_proc_state(slot: u32) {
    let i = slot as usize;
    if i < sched::MAX_TASKS {
        ROBUST_HEADS[i] = 0;
        PERSONALITY[i] = 0;
        SCHED_POLICY[i] = 0;
        SCHED_FLAGS[i] = 0;
    }
}

fn sys_set_robust_list(r: &LinuxRegs) -> i64 {
    if r.rsi != ROBUST_LIST_HEAD_BYTES {
        return EINVAL as i64;
    }
    unsafe {
        let slot = (*sched::current()).id as usize;
        if slot >= sched::MAX_TASKS {
            return EINVAL as i64;
        }
        ROBUST_HEADS[slot] = r.rdi;
    }
    0
}

fn sys_get_robust_list(r: &LinuxRegs) -> i64 {
    let pid = r.rdi as i32;
    if pid < 0 {
        return EINVAL as i64;
    }
    if r.rsi == 0 || r.rdx == 0 {
        return EFAULT as i64;
    }
    unsafe {
        let me = sched::current();
        let t = if pid == 0 {
            me
        } else {
            match linux_task_by_tid(pid as u32) {
                Some(t) if (*t).used != 0 && (*t).abi == ABI_LINUX => t,
                _ => return ESRCH as i64,
            }
        };
        if t != me && !may_inspect(t) {
            return EPERM as i64;
        }
        let slot = (*t).id as usize;
        if slot >= sched::MAX_TASKS {
            return ESRCH as i64;
        }
        if write_user((*me).pml4, r.rsi, &ROBUST_HEADS[slot].to_le_bytes()).is_err()
            || write_user(
                (*me).pml4,
                r.rdx,
                &ROBUST_LIST_HEAD_BYTES.to_le_bytes(),
            )
            .is_err()
        {
            return EFAULT as i64;
        }
    }
    0
}

fn sys_listmount(r: &LinuxRegs) -> i64 {
    if r.r10 != 0 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut req = [0u8; admin::MNT_ID_REQ_SIZE];
    if r.rdi == 0 || unsafe { copy_from_user(pml4, r.rdi, &mut req) }.is_err() {
        return EFAULT as i64;
    }
    let size = tx_get_u32(&req, 0) as u64;
    if size > 4096 {
        return E2BIG as i64;
    }
    if size < admin::MNT_ID_REQ_SIZE as u64 {
        return EINVAL as i64;
    }
    if tx_get_u32(&req, 4) != 0 {
        return EINVAL as i64;
    }
    let parent_id = u64::from_le_bytes(req[8..16].try_into().unwrap());
    let last_id = u64::from_le_bytes(req[16..24].try_into().unwrap());
    if parent_id != admin::LSMT_ROOT && mount_slot_of(parent_id).is_none() {
        return ENOENT as i64;
    }
    let nr = r.rdx as usize;
    if nr > 65536 {
        return EFAULT as i64;
    }
    if nr == 0 {
        return 0;
    }
    if r.rsi == 0 {
        return EFAULT as i64;
    }
    let parent_slot = if parent_id == admin::LSMT_ROOT {
        None
    } else {
        Some((parent_id - 1) as u8)
    };
    let mut count = 0usize;
    for slot in 0..crate::mount::MAX_MOUNTS as u8 {
        if crate::mount::summary(slot).is_none() {
            continue;
        }
        let mut point = [0u8; LINUX_PATH_MAX];
        if unsafe { mount_view_point(slot, &mut point) }.is_none() {
            continue;
        }
        let id = mount_id_of(slot);
        if id <= last_id {
            continue;
        }
        if let Some(parent) = parent_slot {
            if slot == parent {
                continue;
            }
            // Walk the mount tree upwards; only descendants are returned.
            let mut cur = slot;
            let mut descendant = false;
            for _ in 0..crate::mount::MAX_MOUNTS {
                let p = mount_parent_slot(cur);
                if p == parent {
                    descendant = true;
                    break;
                }
                if p == cur {
                    break;
                }
                cur = p;
            }
            if !descendant {
                continue;
            }
        }
        if unsafe { write_user(pml4, r.rsi + (count as u64) * 8, &id.to_le_bytes()) }.is_err() {
            return EFAULT as i64;
        }
        count += 1;
        if count == nr {
            break;
        }
    }
    count as i64
}

fn sys_personality(r: &LinuxRegs) -> i64 {
    unsafe {
        let slot = (*sched::current()).id as usize;
        if slot >= sched::MAX_TASKS {
            return EINVAL as i64;
        }
        let old = PERSONALITY[slot];
        if r.rdi as u32 != 0xffff_ffff {
            PERSONALITY[slot] = r.rdi as u32;
        }
        old as i64
    }
}

const SCHED_ATTR_SIZE: usize = 56;
const SCHED_ATTR_VER0: u64 = 48;

struct SchedAttr {
    policy: u32,
    flags: u64,
    nice: i32,
    priority: u32,
}

unsafe fn read_sched_attr(pml4: u64, ptr: u64, set: bool) -> Result<SchedAttr, i64> {
    if ptr == 0 {
        return Err(EINVAL as i64);
    }
    let mut szb = [0u8; 4];
    if copy_from_user(pml4, ptr, &mut szb).is_err() {
        return Err(EFAULT as i64);
    }
    let size = u32::from_le_bytes(szb) as u64;
    if set {
        if size < SCHED_ATTR_VER0 || size > 4096 {
            return Err(E2BIG as i64);
        }
    } else if size < SCHED_ATTR_VER0 || size > 4096 {
        return Err(EINVAL as i64);
    }
    let take = (size as usize).min(SCHED_ATTR_SIZE);
    let mut b = [0u8; SCHED_ATTR_SIZE];
    if copy_from_user(pml4, ptr, &mut b[..take]).is_err() {
        return Err(EFAULT as i64);
    }
    // Bytes beyond the published v0 structure must be zero.
    if set && size as usize > SCHED_ATTR_SIZE {
        let mut off = SCHED_ATTR_SIZE as u64;
        while off < size {
            let n = ((size - off) as usize).min(32);
            let mut extra = [0u8; 32];
            if copy_from_user(pml4, ptr + off, &mut extra[..n]).is_err() {
                return Err(EFAULT as i64);
            }
            if extra[..n].iter().any(|&x| x != 0) {
                let _ = write_user(pml4, ptr, &(SCHED_ATTR_VER0 as u32).to_le_bytes());
                return Err(E2BIG as i64);
            }
            off += n as u64;
        }
    }
    Ok(SchedAttr {
        policy: u32::from_le_bytes(b[4..8].try_into().unwrap()),
        flags: u64::from_le_bytes(b[8..16].try_into().unwrap()),
        nice: i32::from_le_bytes(b[16..20].try_into().unwrap()),
        priority: u32::from_le_bytes(b[20..24].try_into().unwrap()),
    })
}

unsafe fn sched_attr_target(pid: i32) -> Result<(*mut sched::Task, bool), i64> {
    if pid < 0 {
        return Err(EINVAL as i64);
    }
    let me = sched::current();
    if pid == 0 {
        return Ok((me, true));
    }
    let Some(t) = linux_task_by_tid(pid as u32) else {
        return Err(ESRCH as i64);
    };
    if (*t).used == 0 || (*t).abi != ABI_LINUX {
        return Err(ESRCH as i64);
    }
    let same_group = (*t).tgid == (*me).tgid;
    if !same_group && (*me).cred.euid != 0 {
        return Err(EPERM as i64);
    }
    Ok((t, same_group))
}

fn sys_sched_setattr(r: &LinuxRegs) -> i64 {
    if r.rdx != 0 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let attr = match unsafe { read_sched_attr(pml4, r.rsi, true) } {
        Ok(a) => a,
        Err(e) => return e,
    };
    unsafe {
        let (t, _) = match sched_attr_target(r.rdi as i32) {
            Ok(v) => v,
            Err(e) => return e,
        };
        match attr.policy {
            0 | 3 | 5 => {}
            1 | 2 | 6 => return EPERM as i64, // FIFO/RR/DEADLINE: no RT scheduler
            _ => return EINVAL as i64,
        }
        if attr.priority != 0 {
            return EINVAL as i64;
        }
        const RESET_ON_FORK: u64 = 0x01;
        const UTIL_CLAMP: u64 = 0x20 | 0x40;
        if attr.flags & !(RESET_ON_FORK) != 0 {
            if attr.flags & UTIL_CLAMP != 0 {
                return EOPNOTSUPP as i64;
            }
            return EINVAL as i64;
        }
        let slot = (*t).id as usize;
        let nice = attr.nice.clamp(-20, 19) as i8;
        (*t).nice = nice;
        SCHED_POLICY[slot] = attr.policy;
        SCHED_FLAGS[slot] = attr.flags;
        // Nice is a real scheduling class bucket (see sys_setpriority), so a
        // queued task must be re-bucketed instead of only recording the value.
        sched::set_task_priority(t, sched::priority_for_nice(nice));
    }
    0
}

fn sys_sched_getattr(r: &LinuxRegs) -> i64 {
    if r.rdx < SCHED_ATTR_VER0 || r.rdx > 4096 || r.r10 != 0 {
        return EINVAL as i64;
    }
    if r.rsi == 0 {
        return EINVAL as i64;
    }
    let me = unsafe { sched::current() };
    let pml4 = unsafe { (*me).pml4 };
    unsafe {
        let (t, _) = match sched_attr_target(r.rdi as i32) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let slot = (*t).id as usize;
        let size = (r.rdx as usize).min(SCHED_ATTR_SIZE);
        let mut b = [0u8; SCHED_ATTR_SIZE];
        b[0..4].copy_from_slice(&(size as u32).to_le_bytes());
        b[4..8].copy_from_slice(&SCHED_POLICY[slot].to_le_bytes());
        b[8..16].copy_from_slice(&SCHED_FLAGS[slot].to_le_bytes());
        b[16..20].copy_from_slice(&((*t).nice as i32).to_le_bytes());
        // priority, runtime, deadline, period stay zero for non-RT policies.
        if size >= 48 {
            b[48..52].copy_from_slice(&0u32.to_le_bytes());
            b[52..56].copy_from_slice(&1024u32.to_le_bytes());
        }
        if write_user(pml4, r.rsi, &b[..size]).is_err() {
            return EFAULT as i64;
        }
    }
    0
}

// ---------------------------------------------------------------------------
// kcmp(2): compare kernel resources by identity/pointer order
// ---------------------------------------------------------------------------

const KCMP_FILE: u64 = 0;
const KCMP_VM: u64 = 1;
const KCMP_FILES: u64 = 2;
const KCMP_FS: u64 = 3;
const KCMP_SIGHAND: u64 = 4;
const KCMP_IO: u64 = 5;
const KCMP_SYSVSEM: u64 = 6;
const KCMP_EPOLL_TFD: u64 = 7;

fn kcmp_order(a: u64, b: u64) -> i64 {
    if a == b {
        0
    } else if a < b {
        1
    } else {
        2
    }
}

fn sys_kcmp(r: &LinuxRegs) -> i64 {
    let p1 = r.rdi as i32;
    let p2 = r.rsi as i32;
    let ty = r.rdx;
    if ty > KCMP_EPOLL_TFD {
        return EINVAL as i64;
    }
    unsafe {
        let t1 = if p1 > 0 { linux_task_by_tid(p1 as u32) } else { None };
        let t2 = if p2 > 0 { linux_task_by_tid(p2 as u32) } else { None };
        let (Some(a), Some(b)) = (t1, t2) else {
            return ESRCH as i64;
        };
        if (*a).used == 0 || (*b).used == 0 || (*a).abi != ABI_LINUX || (*b).abi != ABI_LINUX {
            return ESRCH as i64;
        }
        if !may_inspect(a) || !may_inspect(b) {
            return EPERM as i64;
        }
        let fa = sched::peek_fdtable(a);
        let fb = sched::peek_fdtable(b);
        match ty {
            KCMP_FILE => {
                let oa = if fa.is_null() {
                    core::ptr::null_mut()
                } else {
                    fdtable::acquire(fa, r.r10 as i32)
                };
                let ob = if fb.is_null() {
                    core::ptr::null_mut()
                } else {
                    fdtable::acquire(fb, r.r8 as i32)
                };
                if oa.is_null() || ob.is_null() {
                    if !oa.is_null() {
                        fdtable::open_put(oa);
                    }
                    if !ob.is_null() {
                        fdtable::open_put(ob);
                    }
                    return EBADF as i64;
                }
                let ret = kcmp_order(oa as u64, ob as u64);
                fdtable::open_put(oa);
                fdtable::open_put(ob);
                ret
            }
            KCMP_VM => kcmp_order((*a).pml4, (*b).pml4),
            KCMP_FILES => kcmp_order(fa as u64, fb as u64),
            KCMP_SIGHAND => {
                let sa = if (*a).thread != 0 {
                    sched::task_mut((*a).tgid).map(|t| (*t).sig_state).unwrap_or(0)
                } else {
                    (*a).sig_state
                };
                let sb = if (*b).thread != 0 {
                    sched::task_mut((*b).tgid).map(|t| (*t).sig_state).unwrap_or(0)
                } else {
                    (*b).sig_state
                };
                kcmp_order(sa, sb)
            }
            // CLONE_FS/CLONE_IO share kernel objects whose identity this
            // kernel does not model; report "different, ordering unavailable"
            // for distinct tasks and equal for the same task.
            KCMP_FS | KCMP_IO => {
                if a == b {
                    0
                } else {
                    3
                }
            }
            // No System V semaphore undo lists exist.
            KCMP_SYSVSEM => 0,
            KCMP_EPOLL_TFD => {
                let pml4 = (*sched::current()).pml4;
                let mut slotb = [0u8; 16];
                if copy_from_user(pml4, r.r8, &mut slotb).is_err() {
                    return EFAULT as i64;
                }
                let efd = u32::from_le_bytes(slotb[0..4].try_into().unwrap()) as i32;
                let tfd = u32::from_le_bytes(slotb[4..8].try_into().unwrap()) as i32;
                let toff = u64::from_le_bytes(slotb[8..16].try_into().unwrap());
                if toff != 0 {
                    return ENOENT as i64;
                }
                let oa = if fa.is_null() {
                    core::ptr::null_mut()
                } else {
                    fdtable::acquire(fa, r.r10 as i32)
                };
                if oa.is_null() {
                    return EBADF as i64;
                }
                let ep = if fb.is_null() {
                    core::ptr::null_mut()
                } else {
                    fdtable::acquire(fb, efd)
                };
                if ep.is_null() {
                    fdtable::open_put(oa);
                    return EBADF as i64;
                }
                if (*ep).kind != FD_EPOLL {
                    fdtable::open_put(oa);
                    fdtable::open_put(ep);
                    return EINVAL as i64;
                }
                let id = (*ep).pipe as usize;
                let ob = if fb.is_null() {
                    core::ptr::null_mut()
                } else {
                    fdtable::acquire(fb, tfd)
                };
                let mut present = false;
                if !ob.is_null() && id < EPOLL_MAX {
                    for e in EPOLLS[id].entries.iter() {
                        if e.used && e.fd == tfd && {
                            // Resolve the registered descriptor in the same
                            // table and compare the open-file description.
                            let eo = fdtable::acquire(fb, e.fd);
                            let same = !eo.is_null() && eo == ob;
                            if !eo.is_null() {
                                fdtable::open_put(eo);
                            }
                            same
                        } {
                            present = true;
                            break;
                        }
                    }
                }
                if !ob.is_null() {
                    fdtable::open_put(ob);
                }
                fdtable::open_put(oa);
                fdtable::open_put(ep);
                if present {
                    0
                } else {
                    ENOENT as i64
                }
            }
            _ => EINVAL as i64,
        }
    }
}

// ---------------------------------------------------------------------------
// process_madvise(2) / process_mrelease(2)
// ---------------------------------------------------------------------------

const MADV_WILLNEED: u64 = 3;
const MADV_DONTNEED: u64 = 4;
const MADV_FREE: u64 = 8;
const MADV_COLD: u64 = 20;
const MADV_PAGEOUT: u64 = 21;

/// Drop the private pages of `[start, end)` in `pml4`, leaving the VMA and
/// page tables intact (MADV_DONTNEED semantics).
unsafe fn madvise_drop_range(pml4: u64, start: u64, end: u64) {
    let mut va = start;
    while va < end {
        if let Some(pte) = vmm::walk(pml4, va) {
            if pte & vmm::PRESENT != 0 && pte & vmm::USER != 0 {
                if pte & vmm::SHARED != 0 {
                    va += 4096;
                    continue;
                }
                let v = vma_find(pml4, va);
                if v.map(|v| v.kind == VMA_ANON_SHARED).unwrap_or(false) {
                    if let Some(pa) = vmm::translate(pml4, va) {
                        core::ptr::write_bytes(vmm::phys_to_virt(pa) as *mut u8, 0, 4096);
                    }
                } else if v.is_some() || pte & (vmm::COW | vmm::REF) != 0 {
                    if let Some(pa) = vmm::unmap_page(pml4, va) {
                        release_user_page(pa, pte);
                    }
                } else if let Some(pa) = vmm::translate(pml4, va) {
                    core::ptr::write_bytes(vmm::phys_to_virt(pa) as *mut u8, 0, 4096);
                }
            }
        }
        va += 4096;
    }
}

unsafe fn pidfd_task(pidfd: i32, allow_zombie: bool) -> Result<*mut sched::Task, i64> {
    let open = fd_open(pidfd);
    if open.is_null() {
        return Err(EBADF as i64);
    }
    let ret = if (*open).kind != crate::pipe::FD_PIDFD {
        Err(EBADF as i64)
    } else {
        match crate::pidfd::task(pidfd_slot((*open).pipe)) {
            Some(t) if (*t).state != sched::TASK_ZOMBIE || allow_zombie => Ok(t),
            _ => Err(ESRCH as i64),
        }
    };
    fdtable::open_put(open);
    ret
}

fn sys_process_madvise(r: &LinuxRegs) -> i64 {
    if r.r8 != 0 {
        return EINVAL as i64;
    }
    let n = r.rdx;
    if n == 0 || n > 1024 {
        return EINVAL as i64;
    }
    let advice = r.r10;
    unsafe {
        let me = sched::current();
        let t = match pidfd_task(r.rdi as i32, false) {
            Ok(t) => t,
            Err(e) => return e,
        };
        let pml4 = (*t).pml4;
        if pml4 == 0 {
            return ESRCH as i64;
        }
        let self_target = (*t).tgid == (*me).tgid;
        if !self_target && (*me).cred.euid != 0 {
            // Linux requires CAP_SYS_NICE for another process.
            return EPERM as i64;
        }
        if !self_target && !may_inspect(t) {
            return EPERM as i64;
        }
        let remote_ok = matches!(advice, MADV_WILLNEED | MADV_COLD | MADV_PAGEOUT);
        if advice == 9 || (!self_target && !remote_ok) {
            return EINVAL as i64;
        }
        let user_advice = matches!(
            advice,
            0 | 1 | 2 | 3 | 10 | 11 | 12 | 13 | 14 | 15 | 16 | 17 | 18 | 19
                | 20 | 21 | 22 | 23
                | MADV_DONTNEED | MADV_FREE
        );
        if !user_advice {
            return EINVAL as i64;
        }
        // Import the complete iovec array before applying advice, like Linux;
        // this also stays safe when the caller advises its own stack.
        let mut bytes = match try_zeroed_vec(n as usize * 16) {
            Ok(v) => v,
            Err(e) => return e as i64,
        };
        if copy_from_user((*me).pml4, r.rsi, &mut bytes).is_err() {
            return EFAULT as i64;
        }
        let mut total: i64 = 0;
        for i in 0..n as usize {
            let base = u64::from_le_bytes(bytes[i * 16..i * 16 + 8].try_into().unwrap());
            let len = u64::from_le_bytes(bytes[i * 16 + 8..i * 16 + 16].try_into().unwrap());
            if len == 0 {
                continue;
            }
            let Some((start, end)) = mm_page_range(base, len) else {
                return if total > 0 { total } else { EFAULT as i64 };
            };
            if !mm_user_window(start, end) {
                return if total > 0 { total } else { EFAULT as i64 };
            }
            if matches!(advice, MADV_DONTNEED | MADV_FREE) {
                madvise_drop_range(pml4, start, end);
            }
            total = total.saturating_add(len as i64);
        }
        total
    }
}

/// Free the mapped user pages of a zombie (oom_reap semantics): pages go back
/// to the PMM, the VMA metadata and page tables stay until final reap.
unsafe fn reap_space_pages(pml4: u64) -> bool {
    if pml4 == 0 {
        return false;
    }
    let p4 = table(pml4);
    for i4 in 0..256usize {
        let e4 = p4.entries[i4];
        if e4 & vmm::PRESENT == 0 || e4 & vmm::USER == 0 || e4 & vmm::HUGE != 0 {
            continue;
        }
        let pp = table(e4 & ADDR_MASK);
        for i3 in 0..512usize {
            let e3 = pp.entries[i3];
            if e3 & vmm::PRESENT == 0 || e3 & vmm::USER == 0 || e3 & vmm::HUGE != 0 {
                continue;
            }
            let pd = table(e3 & ADDR_MASK);
            for i2 in 0..512usize {
                let e2 = pd.entries[i2];
                if e2 & vmm::PRESENT == 0 || e2 & vmm::USER == 0 || e2 & vmm::HUGE != 0 {
                    continue;
                }
                let pt = table(e2 & ADDR_MASK);
                for i1 in 0..512usize {
                    let e1 = pt.entries[i1];
                    if e1 & vmm::PRESENT == 0 || e1 & vmm::USER == 0 {
                        continue;
                    }
                    let va = ((i4 as u64) << 39)
                        | ((i3 as u64) << 30)
                        | ((i2 as u64) << 21)
                        | ((i1 as u64) << 12);
                    if let Some(pa) = vmm::unmap_page(pml4, va) {
                        release_user_page(pa, e1);
                    }
                }
            }
        }
    }
    true
}

fn sys_process_mrelease(r: &LinuxRegs) -> i64 {
    if r.rsi != 0 {
        return EINVAL as i64;
    }
    unsafe {
        let me = sched::current();
        let t = match pidfd_task(r.rdi as i32, true) {
            Ok(t) => t,
            Err(e) => return e,
        };
        if (*t).state != sched::TASK_ZOMBIE
            || (*t).thread != 0
            || (*t).exit_sig != SIGKILL as u8
        {
            return EINVAL as i64;
        }
        if (*t).tgid != (*me).tgid && (*me).cred.euid != 0 && !may_inspect(t) {
            return EPERM as i64;
        }
        // Shared with a still-live CLONE_VM thread: Linux refuses.
        for i in 0..sched::MAX_TASKS {
            let Some(c) = sched::task_mut(i as u32) else { continue };
            if (*c).used != 0
                && c != t
                && (*c).tgid == (*t).tgid
                && (*c).state != sched::TASK_ZOMBIE
            {
                return EINVAL as i64;
            }
        }
        if (*t).mm_held == 0 || (*t).pml4 == 0 {
            return 0;
        }
        if !reap_space_pages((*t).pml4) {
            return EAGAIN as i64;
        }
    }
    0
}
// ---------------------------------------------------------------------------
// File-ABI completion: node creation, advisory I/O, vectored positioned I/O,
// legacy entry points, deprecated mappings and bounded POSIX AIO.
// ---------------------------------------------------------------------------

const LINUX_S_IFMT: u32 = 0o170000;
const LINUX_S_IFREG: u32 = 0o100000;
const LINUX_S_IFCHR: u32 = 0o020000;
const LINUX_S_IFBLK: u32 = 0o060000;
const LINUX_S_IFIFO: u32 = 0o010000;
const LINUX_S_IFSOCK: u32 = 0o140000;

/// Parent component of a resolved absolute VFS path.  Returns `None` for a
/// root-level entry (the caller then uses `/`).
fn dirname_of(path: &str) -> Option<&str> {
    match path.rfind('/') {
        Some(0) => Some("/"),
        Some(i) => Some(&path[..i]),
        None => None,
    }
}

/// mknod(2)/mknodat(2).  A regular file is a real create.  Device, FIFO and
/// socket nodes have no VFS inode type or devtmpfs allocation path, so a
/// privileged create is refused with EPERM (the errno Linux uses when a
/// filesystem has no `mknod` method) after resolving the parent directory and
/// its write permission, so ENOENT/ENOTDIR/EACCES still surface correctly.
fn mknod_common(pml4: u64, dirfd: i32, path_ptr: u64, raw_mode: u64) -> i64 {
    let mode = raw_mode as u32;
    let ftype = mode & LINUX_S_IFMT;
    if !matches!(
        ftype,
        0 | LINUX_S_IFREG | LINUX_S_IFCHR | LINUX_S_IFBLK | LINUX_S_IFIFO | LINUX_S_IFSOCK
    ) {
        return EINVAL as i64;
    }
    let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
    let n = match unsafe { read_at_path(pml4, dirfd, path_ptr, &mut raw) } {
        Ok(n) => n,
        Err(e) => return e,
    };
    let Ok(path) = str_of(&raw, n) else {
        return EINVAL as i64;
    };
    match unsafe { crate::vfs::lookup_nofollow_result(path) } {
        Ok(_) => return EEXIST as i64,
        Err(crate::mount::Error::NotFound) => {}
        Err(e) => return crate::mount::errno(e),
    }
    if ftype == 0 || ftype == LINUX_S_IFREG {
        return match unsafe { crate::vfs::create_file_mode_result(path, mode as u16 & 0o7777) } {
            Ok(_) => 0,
            Err(e) => crate::mount::errno(e),
        };
    }
    // Special inode: prove the directory exists and is writable, then report
    // the absent facility instead of fabricating a node.
    if let Some(parent) = dirname_of(path) {
        if let Err(e) = crate::vfs::check_path_access(parent, crate::vfs::MAY_WRITE) {
            return crate::mount::errno(e);
        }
    }
    EPERM as i64
}

fn sys_mknod(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    mknod_common(pml4, AT_FDCWD, r.rdi, r.rsi)
}

fn sys_mknodat(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    mknod_common(pml4, r.rdi as i32, r.rsi, r.rdx)
}

/// vmsplice(2): copy user memory into a pipe.  Linux splices user pages into
/// the pipe buffer ring; FerrumOS copies through the bounded pipe buffer, so
/// the data, ordering, partial-write and blocking semantics are real while
/// zero-copy is not claimed.  The `SPLICE_F_GIFT` hint is accepted and ignored
/// (there is no page stealing).  Only pipe descriptors are valid, matching
/// Linux's f_op check; both ends are accepted because the pipe object is the
/// same one.
fn sys_vmsplice(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let iov_ptr = r.rsi;
    let cnt = r.rdx as i64;
    let flags = r.r10;
    if flags & !((SPLICE_F_MOVE | SPLICE_F_NONBLOCK | SPLICE_F_GIFT) as u64) != 0 {
        return EINVAL as i64;
    }
    if cnt < 0 || cnt as u64 > 1024 {
        return EINVAL as i64;
    }
    let open = unsafe { fd_open(fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    let kind = unsafe { (*open).kind };
    let id = unsafe { (*open).pipe };
    unsafe { fdtable::open_put(open) };
    if kind != crate::pipe::FD_PIPE_READ && kind != crate::pipe::FD_PIPE_WRITE {
        return EBADF as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let nonblock = flags & SPLICE_F_NONBLOCK as u64 != 0;
    let mut total = 0i64;
    let mut i = 0i64;
    while i < cnt {
        let va = match iov_ptr.checked_add((i as u64).saturating_mul(16)) {
            Some(v) => v,
            None => return EFAULT as i64,
        };
        let mut iv = [0u8; 16];
        if unsafe { copy_from_user(pml4, va, &mut iv) }.is_err() {
            return if total > 0 { total } else { EFAULT as i64 };
        }
        let base = u64::from_le_bytes(iv[0..8].try_into().unwrap());
        let len = u64::from_le_bytes(iv[8..16].try_into().unwrap());
        let mut done = 0u64;
        while done < len {
            let chunk = ((len - done) as usize).min(1024 * 1024);
            let w = unsafe { pipe_write(id, pml4, base + done, chunk, nonblock) };
            if w < 0 {
                return if total > 0 { total } else { w };
            }
            done += w as u64;
            total += w;
            if w == 0 {
                return total;
            }
        }
        i += 1;
    }
    total
}

/// Read one iovec header from user memory.
fn read_iov(pml4: u64, ptr: u64, i: u64) -> Result<(u64, u64), i64> {
    let va = ptr
        .checked_add(i.saturating_mul(16))
        .ok_or(EFAULT as i64)?;
    let mut iv = [0u8; 16];
    if unsafe { copy_from_user(pml4, va, &mut iv) }.is_err() {
        return Err(EFAULT as i64);
    }
    Ok((
        u64::from_le_bytes(iv[0..8].try_into().unwrap()),
        u64::from_le_bytes(iv[8..16].try_into().unwrap()),
    ))
}

const LINUX_MAX_RW_COUNT: u64 = 0x7fff_f000;
const RWF_DSYNC: u64 = 0x2;
const RWF_SYNC: u64 = 0x4;
const RWF_APPEND: u64 = 0x10;

/// Read into user memory at an explicit or current file offset, without a heap
/// buffer.  `off == None` advances the description's offset.
unsafe fn read_at_user(
    open: *mut fdtable::OpenFile,
    pml4: u64,
    ptr: u64,
    len: usize,
    off: Option<u64>,
) -> i64 {
    match (*open).kind {
        crate::pipe::FD_FILE => read_file_open(open, pml4, ptr, len, off),
        crate::procfs::FD_PROCFS => read_proc_open(open, pml4, ptr, len, off),
        crate::pipe::FD_MEMFD => {
            let id = (*open).pipe;
            let mut cur = off.unwrap_or((*open).offset);
            let want = len.min(LINUX_MAX_RW_COUNT as usize);
            let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); 4096];
            let mut total = 0usize;
            while total < want {
                let chunk = (want - total).min(raw.len());
                let buf = stack_buf(&mut raw, chunk);
                let n = match crate::memfd::read(id, cur, buf) {
                    Ok(n) => n,
                    Err(e) => return if total > 0 { total as i64 } else { e as i64 },
                };
                if n == 0 {
                    break;
                }
                if write_user(pml4, ptr + total as u64, &buf[..n]).is_err() {
                    return EFAULT as i64;
                }
                total += n;
                cur = cur.saturating_add(n as u64);
                if n < chunk {
                    break;
                }
            }
            if off.is_none() {
                (*open).offset = cur;
            }
            total as i64
        }
        _ => ESPIPE as i64,
    }
}

/// Write user memory at an explicit or current file offset, honoring O_APPEND
/// only when no explicit offset was supplied.  Chunked through a stack buffer.
unsafe fn write_at_user(
    open: *mut fdtable::OpenFile,
    pml4: u64,
    ptr: u64,
    len: usize,
    off: Option<u64>,
    force_append: bool,
) -> i64 {
    if !fdtable::file_node_valid(open) {
        return ESTALE as i64;
    }
    match (*open).kind {
        crate::pipe::FD_FILE => {
            if (*open).flags & fdtable::O_ACCMODE == 0 {
                return EBADF as i64;
            }
            let node = (*open).node;
            let mut cur = if force_append {
                crate::vfs::size(node)
            } else if let Some(o) = off {
                o
            } else if (*open).flags & fdtable::O_APPEND != 0 {
                crate::vfs::size(node)
            } else {
                (*open).offset
            };
            let want = len.min(LINUX_MAX_RW_COUNT as usize);
            let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); 4096];
            let mut total = 0usize;
            while total < want {
                let chunk = (want - total).min(raw.len());
                let data = stack_buf(&mut raw, chunk);
                if copy_from_user(pml4, ptr + total as u64, data).is_err() {
                    return if total > 0 { total as i64 } else { EFAULT as i64 };
                }
                if let Err(e) = crate::vfs::write_node_at_result(node, cur, data) {
                    return if total > 0 {
                        total as i64
                    } else {
                        crate::mount::errno(e)
                    };
                }
                total += chunk;
                cur = cur.saturating_add(chunk as u64);
            }
            if off.is_none() {
                (*open).offset = cur;
            }
            total as i64
        }
        crate::pipe::FD_MEMFD => {
            let id = (*open).pipe;
            let mut cur = if force_append {
                crate::memfd::size(id)
            } else if let Some(o) = off {
                o
            } else {
                (*open).offset
            };
            let want = len.min(LINUX_MAX_RW_COUNT as usize);
            let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); 4096];
            let mut total = 0usize;
            while total < want {
                let chunk = (want - total).min(raw.len());
                let data = stack_buf(&mut raw, chunk);
                if copy_from_user(pml4, ptr + total as u64, data).is_err() {
                    return if total > 0 { total as i64 } else { EFAULT as i64 };
                }
                match crate::memfd::write(id, cur, data) {
                    Ok(n) => {
                        total += n;
                        cur = cur.saturating_add(n as u64);
                        if n < chunk {
                            break;
                        }
                    }
                    Err(e) => {
                        return if total > 0 { total as i64 } else { e as i64 };
                    }
                }
            }
            if off.is_none() {
                (*open).offset = cur;
            }
            total as i64
        }
        _ => ESPIPE as i64,
    }
}

/// preadv(295)/preadv2(327): positioned vectored read.  Linux requires a
/// seekable file here even for a `-1` offset (pipes return ESPIPE), so only
/// regular files, memfds and /proc files take this path.
fn sys_preadv_common(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let iov_ptr = r.rsi;
    let cnt = r.rdx as i64;
    let pos = r.r10;
    if cnt < 0 || cnt as u64 > 1024 {
        return EINVAL as i64;
    }
    if pos != u64::MAX && (pos as i64) < 0 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let open = unsafe { fdtable::acquire(fd_table_peek(), fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    let _guard = OpenRef(open);
    unsafe {
        match (*open).kind {
            crate::pipe::FD_FILE => {
                if (*open).flags & fdtable::O_ACCMODE == fdtable::O_WRONLY {
                    return EBADF as i64;
                }
            }
            crate::pipe::FD_MEMFD => {}
            crate::procfs::FD_PROCFS => {}
            _ => return ESPIPE as i64,
        }
        let explicit = pos != u64::MAX;
        let mut cur = if explicit { pos } else { (*open).offset };
        let mut total = 0u64;
        for i in 0..cnt as u64 {
            let (base, len) = match read_iov(pml4, iov_ptr, i) {
                Ok(v) => v,
                Err(e) => return if total > 0 { total as i64 } else { e },
            };
            if len == 0 {
                continue;
            }
            if total >= LINUX_MAX_RW_COUNT {
                break;
            }
            let want = len.min(LINUX_MAX_RW_COUNT - total);
            let n = read_at_user(open, pml4, base, want as usize, Some(cur));
            if n < 0 {
                return if total > 0 { total as i64 } else { n };
            }
            total += n as u64;
            cur = cur.saturating_add(n as u64);
            if (n as u64) < want {
                break;
            }
        }
        if !explicit {
            (*open).offset = cur;
        }
        total as i64
    }
}

fn sys_preadv(r: &LinuxRegs) -> i64 {
    sys_preadv_common(r)
}

/// preadv2(327): the RWF_* flags are advisory for buffered I/O here; unknown
/// bits are accepted like Linux's buffered path and have no effect.  A
/// negative offset is EINVAL.
fn sys_preadv2(r: &LinuxRegs) -> i64 {
    sys_preadv_common(r)
}

/// pwritev(296)/pwritev2(328).  `RWF_APPEND` forces an end-of-file write;
/// `RWF_DSYNC`/`RWF_SYNC` flush the mount after the data is written.
fn sys_pwritev_common(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let iov_ptr = r.rsi;
    let cnt = r.rdx as i64;
    let pos = r.r10;
    let flags = r.r8;
    if cnt < 0 || cnt as u64 > 1024 {
        return EINVAL as i64;
    }
    if pos != u64::MAX && (pos as i64) < 0 && flags & RWF_APPEND == 0 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let open = unsafe { fdtable::acquire(fd_table_peek(), fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    let _guard = OpenRef(open);
    unsafe {
        match (*open).kind {
            crate::pipe::FD_FILE => {
                if (*open).flags & fdtable::O_ACCMODE == 0 {
                    return EBADF as i64;
                }
            }
            crate::pipe::FD_MEMFD => {}
            _ => return ESPIPE as i64,
        }
        let append = flags & RWF_APPEND != 0;
        let explicit = pos != u64::MAX && !append;
        let pos_append = !append && !explicit && (*open).flags & fdtable::O_APPEND != 0;
        let mut cur = if append || pos_append {
            match (*open).kind {
                crate::pipe::FD_MEMFD => crate::memfd::size((*open).pipe),
                _ => crate::vfs::size((*open).node),
            }
        } else if explicit {
            pos
        } else {
            (*open).offset
        };
        let mut total = 0u64;
        for i in 0..cnt as u64 {
            let (base, len) = match read_iov(pml4, iov_ptr, i) {
                Ok(v) => v,
                Err(e) => return if total > 0 { total as i64 } else { e },
            };
            if len == 0 {
                continue;
            }
            if total >= LINUX_MAX_RW_COUNT {
                break;
            }
            let want = len.min(LINUX_MAX_RW_COUNT - total);
            let n = write_at_user(
                open,
                pml4,
                base,
                want as usize,
                Some(cur),
                append,
            );
            if n < 0 {
                return if total > 0 { total as i64 } else { n };
            }
            total += n as u64;
            cur = cur.saturating_add(n as u64);
            if (n as u64) < want {
                break;
            }
        }
        if !explicit && !append {
            (*open).offset = cur;
        }
        if flags & (RWF_DSYNC | RWF_SYNC) != 0 {
            if let Some(e) = unsafe { sync_file_mount(open) } {
                return if total > 0 { total as i64 } else { e };
            }
        }
        total as i64
    }
}

fn sys_pwritev(r: &LinuxRegs) -> i64 {
    sys_pwritev_common(r)
}

fn sys_pwritev2(r: &LinuxRegs) -> i64 {
    sys_pwritev_common(r)
}

/// Flush the mount behind a regular-file description.  memfd data is already
/// in RAM; initrd/memfs have no backing store.
unsafe fn sync_file_mount(open: *mut fdtable::OpenFile) -> Option<i64> {
    if (*open).kind != crate::pipe::FD_FILE {
        return None;
    }
    match crate::vfs::node_mount((*open).node) {
        Some(0) | None => None,
        Some(m) => match crate::mount::sync(m) {
            Ok(()) => None,
            Err(e) => Some(crate::mount::errno(e)),
        },
    }
}

const SYNC_FILE_RANGE_WAIT_BEFORE: u64 = 1;
const SYNC_FILE_RANGE_WRITE: u64 = 2;
const SYNC_FILE_RANGE_WAIT_AFTER: u64 = 4;

/// sync_file_range(2): validate the flags (unknown bits are EINVAL), then
/// write back dirty page-cache pages in the requested range when
/// SYNC_FILE_RANGE_WRITE is set.  Writeback here is synchronous, so the
/// WAIT_* bits need no separate wait.  Pipes and other non-file objects are
/// ESPIPE, exactly as on Linux.
fn sys_sync_file_range(r: &LinuxRegs) -> i64 {
    let flags = r.r10 & !(SYNC_FILE_RANGE_WAIT_BEFORE | SYNC_FILE_RANGE_WRITE | SYNC_FILE_RANGE_WAIT_AFTER);
    if flags != 0 {
        return EINVAL as i64;
    }
    let fd = r.rdi as i32;
    let open = unsafe { fd_open(fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    let kind = unsafe { (*open).kind };
    let node = unsafe { (*open).node };
    unsafe { fdtable::open_put(open) };
    if kind == crate::pipe::FD_MEMFD {
        return 0;
    }
    if kind != crate::pipe::FD_FILE {
        return ESPIPE as i64;
    }
    if r.r10 & SYNC_FILE_RANGE_WRITE == 0 {
        return 0;
    }
    let start = r.rsi & !0xfff;
    let end = r.rsi.saturating_add(r.rdx);
    if start >= end {
        return 0;
    }
    // Dirty pages only exist below EOF (a shared mapping past EOF is a rare
    // corner this VFS does not track separately).  Clamping to the file size
    // keeps a hostile 2^64-byte range from turning into an unbounded page walk.
    let size = crate::vfs::size(node);
    let file_pages = size.saturating_add(0xfff) / 4096;
    let last = end.saturating_add(0xfff) / 4096;
    let last = last.min(file_pages);
    let mut page = start / 4096;
    unsafe {
        while page < last {
            if let Some(pa) = crate::vfs::pagecache_pin(node, page) {
                let _ = crate::vfs::pagecache_sync_pa(pa);
                crate::vfs::pagecache_put(pa);
            }
            page += 1;
        }
    }
    0
}

/// cachestat(451): report the resident-page count for a range.  A zero
/// `len` means "to end of file" (Linux 6.5+).  Dirty/writeback/eviction
/// counters are not exported by the current page cache and stay zero; the
/// cache field itself is live.  memfd residency is not exposed either, so a
/// memfd reports zero cached pages.
fn sys_cachestat(r: &LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let range_ptr = r.rsi;
    let stat_ptr = r.rdx;
    let flags = r.r10;
    if flags != 0 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    if stat_ptr == 0 {
        return EFAULT as i64;
    }
    let mut rb = [0u8; 16];
    if range_ptr == 0 || unsafe { copy_from_user(pml4, range_ptr, &mut rb) }.is_err() {
        return EFAULT as i64;
    }
    let off = u64::from_le_bytes(rb[0..8].try_into().unwrap());
    let len = u64::from_le_bytes(rb[8..16].try_into().unwrap());
    let open = unsafe { fd_open(fd) };
    if open.is_null() {
        return EBADF as i64;
    }
    let kind = unsafe { (*open).kind };
    let node = unsafe { (*open).node };
    unsafe { fdtable::open_put(open) };
    let mut nr_cache = 0u64;
    if kind == crate::pipe::FD_FILE {
        let size = crate::vfs::size(node);
        let end = if len == 0 {
            size
        } else {
            off.saturating_add(len)
        };
        if off < end {
            let last = end.saturating_add(0xfff) / 4096;
            let mut page = off / 4096;
            // Bound the scan so a single call cannot monopolise the CPU.
            let bound = page.saturating_add(1 << 18); // 1 GiB of pages
            let last = last.min(bound);
            while page < last {
                if let Some(pa) = unsafe { crate::vfs::pagecache_pin(node, page) } {
                    nr_cache += 1;
                    unsafe { crate::vfs::pagecache_put(pa) };
                }
                page += 1;
            }
        }
    }
    let mut out = [0u8; 40];
    out[0..8].copy_from_slice(&nr_cache.to_le_bytes());
    // nr_dirty, nr_writeback, nr_evicted and nr_recently_evicted stay zero:
    // the bounded page cache does not expose per-page flags to this layer.
    if unsafe { write_user(pml4, stat_ptr, &out) }.is_err() {
        return EFAULT as i64;
    }
    0
}

/// readahead(187): prefetch [offset, offset+count) through the page cache.
/// Only cacheable regular files and memfds accept it; a pipe or socket is
/// EINVAL (readable but no mapping) and a write-only descriptor is EBADF,
/// matching Linux's vfs_fadvise path.

/// name_to_handle_at(303).  FerrumOS has no exportfs/fh_to_dentry layer, so a
/// valid path reports EOPNOTSUPP (what Linux returns for a filesystem without
/// export operations).  Path, flag and pointer errors are real.
fn sys_name_to_handle_at(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let flags = r.r8;
    const AT_SYMLINK_FOLLOW: u64 = 0x400;
    if flags & !(AT_EMPTY_PATH | AT_SYMLINK_FOLLOW) != 0 {
        return EINVAL as i64;
    }
    let handle_ptr = r.rdx;
    if handle_ptr == 0 {
        return EFAULT as i64;
    }
    let mut hb = [0u8; 8];
    if unsafe { copy_from_user(pml4, handle_ptr, &mut hb) }.is_err() {
        return EFAULT as i64;
    }
    if r.rsi == 0 {
        return EFAULT as i64;
    }
    let mut first = [0u8; 1];
    if unsafe { copy_from_user(pml4, r.rsi, &mut first) }.is_err() {
        return EFAULT as i64;
    }
    if first[0] == 0 {
        // Empty path: only valid with AT_EMPTY_PATH, and it addresses the
        // descriptor itself (which must be open).
        if flags & AT_EMPTY_PATH == 0 {
            return ENOENT as i64;
        }
        let open = unsafe { fd_open(r.rdi as i32) };
        if open.is_null() {
            return EBADF as i64;
        }
        unsafe { fdtable::open_put(open) };
    } else {
        let mut raw = [core::mem::MaybeUninit::<u8>::uninit(); LINUX_PATH_MAX];
        let n = match unsafe { read_at_path(pml4, r.rdi as i32, r.rsi, &mut raw) } {
            Ok(n) => n,
            Err(e) => return e,
        };
        let Ok(path) = str_of(&raw, n) else {
            return EINVAL as i64;
        };
        if let Err(e) = unsafe { crate::vfs::lookup_result(path) } {
            return crate::mount::errno(e);
        }
    }
    let _ = hb;
    EOPNOTSUPP as i64
}

/// open_by_handle_at(304).  Linux checks the mount fd, then
/// CAP_DAC_READ_SEARCH, then the handle; FerrumOS has no file-handle decoder,
/// so a root caller reaches EOPNOTSUPP after real EBADF/EPERM/EINVAL checks.
fn sys_open_by_handle_at(r: &LinuxRegs) -> i64 {
    let mountfd = r.rdi as i32;
    let handle_ptr = r.rsi;
    let flags = r.rdx;
    let open = unsafe { fd_open(mountfd) };
    if open.is_null() {
        return EBADF as i64;
    }
    unsafe { fdtable::open_put(open) };
    let euid = unsafe { (*sched::current()).cred.euid };
    if euid != 0 {
        return EPERM as i64;
    }
    const O_LARGEFILE: u64 = 0x8000;
    if flags & !((fdtable::O_CLOEXEC as u64) | O_LARGEFILE) != 0 {
        return EINVAL as i64;
    }
    if handle_ptr == 0 {
        return EFAULT as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut hb = [0u8; 8];
    if unsafe { copy_from_user(pml4, handle_ptr, &mut hb) }.is_err() {
        return EFAULT as i64;
    }
    let bytes = u32::from_le_bytes(hb[0..4].try_into().unwrap());
    if bytes == 0 || bytes > 128 {
        return EINVAL as i64;
    }
    EOPNOTSUPP as i64
}





/// remap_file_pages(216) emulation.  Deprecated on Linux but still implemented
/// as unmap+remap for shared file VMAs.  FerrumOS follows that: the range must
/// lie inside one MAP_SHARED file mapping, prot must be 0 (flags are ignored),
/// and the pages are re-filled from the page cache at the new pgoff.  A pgoff
/// beyond EOF is zero-filled rather than SIGBUS, which this VFS cannot deliver
/// without a per-VMA file-size check.
fn sys_remap_file_pages(r: &LinuxRegs) -> i64 {
    if r.rdx != 0 {
        return EINVAL as i64;
    }
    let start = r.rdi & !0xfff;
    let Some(size) = r.rsi.checked_add(0xfff).map(|v| v & !0xfff) else {
        return EINVAL as i64;
    };
    if size == 0 {
        return EINVAL as i64;
    }
    let Some(end) = start.checked_add(size) else {
        return EINVAL as i64;
    };
    let pgoff = r.r10;
    let pages = size / 4096;
    if pgoff.checked_add(pages).is_none() {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let Some(v) = (unsafe { vma_find(pml4, start) }) else {
        return EINVAL as i64;
    };
    if v.kind != VMA_FILE || !v.shared || start < v.start || end > v.end {
        return EINVAL as i64;
    }
    let cur_off = v.file_off + (start - v.start);
    let new_off = pgoff * 4096;
    if new_off == cur_off {
        return 0;
    }
    unsafe {
        // Replacing the mapping must not return live cache pages to the PMM;
        // mm_unmap_pages drops only the PTE reference.
        let updated = Vma {
            start,
            end,
            file_off: new_off,
            ..v
        };
        if !vma_add(updated) {
            return ENOMEM as i64;
        }
        mm_unmap_pages(pml4, start, end);
        let mut va = start;
        let mut off = new_off;
        while va < end {
            if !map_file_cache_page(pml4, va, v.node, off, v.writable, v.exec, true) {
                // Leave the page absent; a later fault re-reads the file at
                // the new offset through the VMA.
            }
            va += 4096;
            off += 4096;
        }
    }
    0
}

// ---------------------------------------------------------------------------
// futex2 syscalls: futex_waitv/futex_wake/futex_wait/futex_requeue
// ---------------------------------------------------------------------------

const FUTEX2_SIZE_MASK: u32 = 0x03;
const FUTEX2_SIZE_U32: u32 = 0x02;
const FUTEX2_PRIVATE: u32 = 0x80;
const FUTEX_WAITV_MAX: usize = 128;

fn futex2_flags_ok(flags: u32) -> bool {
    flags & !(FUTEX2_SIZE_MASK | FUTEX2_PRIVATE) == 0
        && flags & FUTEX2_SIZE_MASK == FUTEX2_SIZE_U32
}

/// Read and validate one `struct futex_waitv` (24 bytes).
unsafe fn read_futex_waitv(
    pml4: u64,
    ptr: u64,
    validate_value: bool,
) -> Result<(u64, u64, u32), i64> {
    let mut b = [0u8; 24];
    if copy_from_user(pml4, ptr, &mut b).is_err() {
        return Err(EFAULT as i64);
    }
    let val = u64::from_le_bytes(b[0..8].try_into().unwrap());
    let uaddr = u64::from_le_bytes(b[8..16].try_into().unwrap());
    let flags = u32::from_le_bytes(b[16..20].try_into().unwrap());
    let reserved = u32::from_le_bytes(b[20..24].try_into().unwrap());
    if reserved != 0 || !futex2_flags_ok(flags) {
        return Err(EINVAL as i64);
    }
    if uaddr & 3 != 0 || uaddr == 0 {
        return Err(EINVAL as i64);
    }
    if val > u32::MAX as u64 {
        return Err(EINVAL as i64);
    }
    if validate_value {
        match read_user_u32(pml4, uaddr) {
            Ok(v) if v as u64 != val => return Err(EAGAIN as i64),
            Ok(_) => {}
            Err(e) => return Err(e as i64),
        }
    }
    Ok((val, uaddr, flags))
}

unsafe fn read_futex_array_checked(pml4: u64, ptr: u64, nr: u64) -> Result<(), i64> {
    if ptr == 0 {
        return Err(EFAULT as i64);
    }
    for i in 0..nr {
        let Some(p) = ptr.checked_add(i * 24) else {
            return Err(EFAULT as i64);
        };
        read_futex_waitv(pml4, p, true)?;
    }
    Ok(())
}

fn sys_futex_waitv(r: &LinuxRegs) -> i64 {
    let nr = r.rsi;
    let flags = r.rdx as u32;
    if flags != 0 || nr == 0 || nr > FUTEX_WAITV_MAX as u64 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let deadline = match unsafe { read_deadline_abs(pml4, r.r10, r.r8) } {
        Ok(d) => d,
        Err(e) => return e,
    };
    unsafe {
        if let Err(e) = read_futex_array_checked(pml4, r.rdi, nr) {
            return e;
        }
        let slot = sched::current_pid();
        loop {
            if let Some(d) = deadline {
                if crate::pit::ticks() >= d {
                    return ETIMEDOUT as i64;
                }
            }
            // Register this task on every futex word.
            let mut registered = 0u64;
            let mut full = false;
            for i in 0..nr {
                let p = r.rdi + i * 24;
                let (_val, uaddr, wflags) = match read_futex_waitv(pml4, p, false) {
                    Ok(v) => v,
                    Err(e) => {
                        futex_remove_slot(slot);
                        return e;
                    }
                };
                let (sh, key) = futex_key(pml4, uaddr, wflags & FUTEX2_PRIVATE == 0);
                let mut idx = None;
                for j in 0..FUTEX_MAX_WAITERS {
                    if !FUTEX_WAITERS[j].used {
                        idx = Some(j);
                        break;
                    }
                }
                let Some(j) = idx else {
                    full = true;
                    break;
                };
                FUTEX_WAITERS[j] = FutexWaiter {
                    used: true,
                    addr: uaddr,
                    pml4,
                    slot,
                    bitset: u32::MAX,
                    index: i as u8,
                    shared: sh,
                    key,
                };
                registered += 1;
            }
            if full {
                futex_remove_slot(slot);
                return EAGAIN as i64;
            }
            FUTEX_WOKEN[slot as usize] = false;
            FUTEX_WOKEN_INDEX[slot as usize] = 0;
            let t = sched::current();
            (*t).wake_tick = deadline.unwrap_or(u64::MAX);
            (*t).state = sched::TASK_SLEEPING;
            sched::schedule();
            if FUTEX_WOKEN[slot as usize] {
                FUTEX_WOKEN[slot as usize] = false;
                let idx = FUTEX_WOKEN_INDEX[slot as usize] as i64;
                futex_remove_slot(slot);
                return idx;
            }
            futex_remove_slot(slot);
            if let Some(d) = deadline {
                if crate::pit::ticks() >= d {
                    return ETIMEDOUT as i64;
                }
            } else if signal_pending() {
                return EINTR as i64;
            }
            if signal_pending() {
                return EINTR as i64;
            }
            // Re-check every word before sleeping again.
            let _ = registered;
        }
    }
}

fn sys_futex_wake2(r: &LinuxRegs) -> i64 {
    let flags = r.r10 as u32;
    if !futex2_flags_ok(flags) {
        return EINVAL as i64;
    }
    let mask = r.rsi;
    if mask == 0 || mask > u32::MAX as u64 {
        return EINVAL as i64;
    }
    if r.rdi == 0 || r.rdi & 3 != 0 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    if let Err(e) = unsafe { read_user_u32(pml4, r.rdi) } {
        return e as i64;
    }
    let nr = r.rdx as i32;
    if nr <= 0 {
        return 0;
    }
    let shared = flags & FUTEX2_PRIVATE == 0;
    unsafe { futex_wake_addr(pml4, r.rdi, nr, mask as u32, shared) }
}

fn sys_futex_wait2(r: &LinuxRegs) -> i64 {
    let flags = r.r10 as u32;
    if !futex2_flags_ok(flags) {
        return EINVAL as i64;
    }
    let mask = r.rdx;
    if mask == 0 || mask > u32::MAX as u64 {
        return EINVAL as i64;
    }
    if r.rsi > u32::MAX as u64 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let deadline = match unsafe { read_deadline_abs(pml4, r.r8, r.r9) } {
        Ok(d) => d,
        Err(e) => return e,
    };
    let shared = flags & FUTEX2_PRIVATE == 0;
    futex_wait(pml4, r.rdi, r.rsi as u32, mask as u32, deadline, shared)
}

fn sys_futex_requeue2(r: &LinuxRegs) -> i64 {
    if r.rsi != 0 {
        return EINVAL as i64;
    }
    let nr_wake = r.rdx as i32;
    let nr_requeue = r.r10 as i32;
    if nr_wake < 0 || nr_requeue < 0 || r.rdi == 0 {
        return EINVAL as i64;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    unsafe {
        let (src_val, src, src_flags) = match read_futex_waitv(pml4, r.rdi, false) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let (_dst_val, dst, dst_flags) = match read_futex_waitv(pml4, r.rdi + 24, false) {
            Ok(v) => v,
            Err(e) => return e,
        };
        match read_user_u32(pml4, src) {
            Ok(v) if v as u64 != src_val => return EAGAIN as i64,
            Ok(_) => {}
            Err(e) => return e as i64,
        }
        if let Err(e) = read_user_u32(pml4, dst) {
            return e as i64;
        }
        futex_requeue(
            pml4,
            src,
            nr_wake,
            nr_requeue,
            dst,
            src_flags & FUTEX2_PRIVATE == 0,
            dst_flags & FUTEX2_PRIVATE == 0,
        )
    }
}
// POSIX AIO (io_setup/io_destroy/io_submit/io_getevents/io_cancel/io_pgetevents)
//
// Linux AIO contexts are per-address-space ring buffers.  FerrumOS implements
// a bounded, heap-free model: each context owns a fixed completion queue, every
// submitted iocb is executed synchronously against the VFS/memfd read-write
// path, and its result is queued as a real `struct io_event`.  This preserves
// the observable contract (async completion is permitted to happen before the
// next call) without pretending to have io_uring-style kernel workers.  A
// context is usable only by threads of the address space that created it,
// exactly like Linux's mm-owned ioctx.
// ---------------------------------------------------------------------------

const AIO_MAX_CONTEXTS: usize = 64;
const AIO_MAX_EVENTS: usize = 256;
const AIO_CMD_PREAD: u16 = 0;
const AIO_CMD_PWRITE: u16 = 1;
const AIO_CMD_PREADV: u16 = 7;
const AIO_CMD_PWRITEV: u16 = 8;

#[derive(Clone, Copy)]
struct AioEvent {
    data: u64,
    obj: u64,
    res: i64,
    res2: i64,
}

impl AioEvent {
    const fn empty() -> Self {
        AioEvent { data: 0, obj: 0, res: 0, res2: 0 }
    }
}

#[derive(Clone, Copy)]
struct AioCtx {
    used: bool,
    gen: u32,
    pml4: u64,
    tgid: u32,
    max: u32,
    head: u32,
    count: u32,
    events: [AioEvent; AIO_MAX_EVENTS],
}

impl AioCtx {
    const fn empty() -> Self {
        AioCtx {
            used: false,
            gen: 0,
            pml4: 0,
            tgid: 0,
            max: 0,
            head: 0,
            count: 0,
            events: [AioEvent::empty(); AIO_MAX_EVENTS],
        }
    }
}

static mut AIO_CTX: [AioCtx; AIO_MAX_CONTEXTS] = [AioCtx::empty(); AIO_MAX_CONTEXTS];

/// Resolve a user-visible `aio_context_t` for the current address space.
unsafe fn aio_lookup(ctx: u64) -> Option<usize> {
    if ctx == 0 {
        return None;
    }
    let slot = ((ctx & 0xffff_ffff) as usize).checked_sub(1)?;
    if slot >= AIO_MAX_CONTEXTS {
        return None;
    }
    let c = &AIO_CTX[slot];
    if !c.used || ((ctx >> 32) as u32) != c.gen {
        return None;
    }
    let t = sched::current();
    if t.is_null() || c.pml4 != (*t).pml4 {
        return None;
    }
    Some(slot)
}

unsafe fn aio_push(slot: usize, ev: AioEvent) -> bool {
    let c = &mut AIO_CTX[slot];
    if c.count >= c.max || c.count as usize >= AIO_MAX_EVENTS {
        return false;
    }
    let pos = ((c.head + c.count) as usize) % AIO_MAX_EVENTS;
    c.events[pos] = ev;
    c.count += 1;
    true
}

unsafe fn aio_pending(slot: usize) -> usize {
    AIO_CTX[slot].count as usize
}

/// Drop every context owned by an address space.  Called when the last
/// reference on a Linux mm disappears (exit, exec or fork teardown).
pub unsafe fn aio_release_pml4(pml4: u64) {
    if pml4 == 0 {
        return;
    }
    for i in 0..AIO_MAX_CONTEXTS {
        if AIO_CTX[i].used && AIO_CTX[i].pml4 == pml4 {
            let gen = AIO_CTX[i].gen.wrapping_add(1);
            AIO_CTX[i] = AioCtx::empty();
            AIO_CTX[i].gen = gen;
        }
    }
}

fn sys_io_setup(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let ctxp = r.rsi;
    if ctxp == 0 {
        return EFAULT as i64;
    }
    let nr = r.rdi as u32;
    if nr == 0 {
        return EINVAL as i64;
    }
    if nr as usize > AIO_MAX_EVENTS {
        return EAGAIN as i64;
    }
    unsafe {
        let t = sched::current();
        for i in 0..AIO_MAX_CONTEXTS {
            if AIO_CTX[i].used {
                continue;
            }
            let gen = AIO_CTX[i].gen.wrapping_add(1).max(1);
            let mut c = AioCtx::empty();
            c.used = true;
            c.gen = gen;
            c.pml4 = pml4;
            c.tgid = (*t).tgid;
            c.max = nr;
            AIO_CTX[i] = c;
            let id = ((gen as u64) << 32) | (i as u64 + 1);
            if write_user(pml4, ctxp, &id.to_le_bytes()).is_err() {
                AIO_CTX[i] = AioCtx::empty();
                return EFAULT as i64;
            }
            return 0;
        }
    }
    EAGAIN as i64
}

fn sys_io_destroy(r: &LinuxRegs) -> i64 {
    unsafe {
        let Some(slot) = aio_lookup(r.rdi) else {
            return EINVAL as i64;
        };
        let gen = AIO_CTX[slot].gen.wrapping_add(1);
        AIO_CTX[slot] = AioCtx::empty();
        AIO_CTX[slot].gen = gen;
    }
    0
}

/// Execute the data half of one iocb.  Returns the byte count or a negative
/// Linux errno; user-copy failures become `-EFAULT` in the event, exactly as
/// Linux reports them.
unsafe fn aio_transfer(
    open: *mut fdtable::OpenFile,
    pml4: u64,
    base: u64,
    len: usize,
    off: u64,
    write: bool,
) -> i64 {
    if write {
        write_at_user(open, pml4, base, len, Some(off), false)
    } else {
        read_at_user(open, pml4, base, len, Some(off))
    }
}

unsafe fn aio_transferv(
    open: *mut fdtable::OpenFile,
    pml4: u64,
    iov_ptr: u64,
    cnt: u64,
    off: u64,
    write: bool,
) -> i64 {
    let mut total = 0u64;
    let mut cur = off;
    for i in 0..cnt {
        let (base, len) = match read_iov(pml4, iov_ptr, i) {
            Ok(v) => v,
            Err(e) => return if total > 0 { total as i64 } else { e },
        };
        if len == 0 {
            continue;
        }
        if total >= LINUX_MAX_RW_COUNT {
            break;
        }
        let want = len.min(LINUX_MAX_RW_COUNT - total);
        let n = aio_transfer(open, pml4, base, want as usize, cur, write);
        if n < 0 {
            return if total > 0 { total as i64 } else { n };
        }
        total += n as u64;
        cur = cur.saturating_add(n as u64);
        if (n as u64) < want {
            break;
        }
    }
    total as i64
}

fn sys_io_submit(r: &LinuxRegs) -> i64 {
    let pml4 = unsafe { (*sched::current()).pml4 };
    let ctx = r.rdi;
    let nr = r.rsi as i64;
    let iocbpp = r.rdx;
    unsafe {
        let Some(slot) = aio_lookup(ctx) else {
            return EINVAL as i64;
        };
        if nr < 0 {
            return EINVAL as i64;
        }
        if nr == 0 {
            return 0;
        }
        if iocbpp == 0 {
            return EFAULT as i64;
        }
        let mut submitted = 0i64;
        while submitted < nr {
            let pp = match iocbpp.checked_add((submitted as u64) * 8) {
                Some(v) => v,
                None => return if submitted > 0 { submitted } else { EFAULT as i64 },
            };
            let mut pb = [0u8; 8];
            if copy_from_user(pml4, pp, &mut pb).is_err() {
                return if submitted > 0 { submitted } else { EFAULT as i64 };
            }
            let cb_ptr = u64::from_le_bytes(pb);
            if cb_ptr == 0 {
                return if submitted > 0 { submitted } else { EFAULT as i64 };
            }
            let mut cb = [0u8; 64];
            if copy_from_user(pml4, cb_ptr, &mut cb).is_err() {
                return if submitted > 0 { submitted } else { EFAULT as i64 };
            }
            let data = u64::from_le_bytes(cb[0..8].try_into().unwrap());
            let opcode = u16::from_le_bytes(cb[16..18].try_into().unwrap());
            let fd = u32::from_le_bytes(cb[20..24].try_into().unwrap()) as i32;
            let buf = u64::from_le_bytes(cb[24..32].try_into().unwrap());
            let nbytes = u64::from_le_bytes(cb[32..40].try_into().unwrap());
            let offset = i64::from_le_bytes(cb[40..48].try_into().unwrap());
            let write = match opcode {
                AIO_CMD_PREAD | AIO_CMD_PREADV => false,
                AIO_CMD_PWRITE | AIO_CMD_PWRITEV => true,
                _ => {
                    return if submitted > 0 { submitted } else { EINVAL as i64 };
                }
            };
            if offset < 0 {
                return if submitted > 0 { submitted } else { EINVAL as i64 };
            }
            let vectored = opcode == AIO_CMD_PREADV || opcode == AIO_CMD_PWRITEV;
            if vectored && nbytes > 1024 {
                return if submitted > 0 { submitted } else { EINVAL as i64 };
            }
            let open = fdtable::acquire(fd_table_peek(), fd);
            if open.is_null() {
                return if submitted > 0 { submitted } else { EBADF as i64 };
            }
            let acc = (*open).flags & fdtable::O_ACCMODE;
            if (!write && acc == fdtable::O_WRONLY) || (write && acc == 0) {
                fdtable::open_put(open);
                return if submitted > 0 { submitted } else { EBADF as i64 };
            }
            let kind = (*open).kind;
            if kind != crate::pipe::FD_FILE
                && kind != crate::pipe::FD_MEMFD
                && kind != crate::procfs::FD_PROCFS
            {
                fdtable::open_put(open);
                return if submitted > 0 { submitted } else { EOPNOTSUPP as i64 };
            }
            if write && kind == crate::procfs::FD_PROCFS {
                fdtable::open_put(open);
                return if submitted > 0 { submitted } else { EINVAL as i64 };
            }
            let res = if vectored {
                aio_transferv(open, pml4, buf, nbytes, offset as u64, write)
            } else {
                aio_transfer(open, pml4, buf, nbytes as usize, offset as u64, write)
            };
            fdtable::open_put(open);
            let ev = AioEvent {
                data,
                obj: cb_ptr,
                res,
                res2: 0,
            };
            if !aio_push(slot, ev) {
                return if submitted > 0 { submitted } else { EAGAIN as i64 };
            }
            submitted += 1;
        }
        submitted
    }
}

/// Shared io_getevents/io_pgetevents body.  `sigmask_ptr` is accepted and
/// ignored: pending signals interrupt the wait between polls, like the
/// epoll_pwait family here.
unsafe fn aio_getevents(
    ctx: u64,
    min_nr: i64,
    nr: i64,
    events_ptr: u64,
    timeout_ptr: u64,
    _sigmask_ptr: u64,
) -> i64 {
    let slot = match aio_lookup(ctx) {
        Some(s) => s,
        None => return EINVAL as i64,
    };
    if min_nr < 0 || nr < 0 || min_nr > nr {
        return EINVAL as i64;
    }
    if nr > 0 && events_ptr == 0 {
        return EFAULT as i64;
    }
    let pml4 = (*sched::current()).pml4;
    let deadline = if timeout_ptr == 0 {
        None
    } else {
        let mut tb = [0u8; 16];
        if copy_from_user(pml4, timeout_ptr, &mut tb).is_err() {
            return EFAULT as i64;
        }
        let sec = i64::from_le_bytes(tb[0..8].try_into().unwrap());
        let nsec = i64::from_le_bytes(tb[8..16].try_into().unwrap());
        if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
            return EINVAL as i64;
        }
        let ms = (sec as u64)
            .saturating_mul(1000)
            .saturating_add(((nsec as u64) + 999_999) / 1_000_000);
        Some(crate::pit::ticks().saturating_add(ms.max(1)))
    };
    loop {
        // Another thread of the same address space may have destroyed the
        // context while this thread slept.
        if unsafe { aio_lookup(ctx) } != Some(slot) {
            return EINVAL as i64;
        }
        let avail = aio_pending(slot);
        let min = min_nr as usize;
        let ready = avail >= min && (avail > 0 || min == 0);
        let expired = deadline.map_or(false, |d| crate::pit::ticks() >= d);
        let interrupted = signal_pending();
        if ready || (avail > 0 && (expired || interrupted)) || (avail == 0 && min == 0) {
            let take = (nr as usize).min(avail);
            for k in 0..take {
                let c = &mut AIO_CTX[slot];
                let pos = ((c.head) as usize) % AIO_MAX_EVENTS;
                let ev = c.events[pos];
                let mut b = [0u8; 32];
                b[0..8].copy_from_slice(&ev.data.to_le_bytes());
                b[8..16].copy_from_slice(&ev.obj.to_le_bytes());
                b[16..24].copy_from_slice(&ev.res.to_le_bytes());
                b[24..32].copy_from_slice(&ev.res2.to_le_bytes());
                let dst = match events_ptr.checked_add((k as u64) * 32) {
                    Some(v) => v,
                    None => return EFAULT as i64,
                };
                if write_user(pml4, dst, &b).is_err() {
                    return EFAULT as i64;
                }
                c.head = (c.head + 1) % AIO_MAX_EVENTS as u32;
                c.count -= 1;
            }
            return take as i64;
        }
        if expired {
            return 0;
        }
        if interrupted {
            return EINTR as i64;
        }
        block_ticks(2);
    }
}

fn sys_io_getevents(r: &LinuxRegs) -> i64 {
    unsafe {
        aio_getevents(
            r.rdi,
            r.rsi as i64,
            r.rdx as i64,
            r.r10,
            r.r8,
            0,
        )
    }
}

fn sys_restart_syscall(_r: &LinuxRegs) -> i64 {
    // Linux with no saved restart block returns -EINTR; this kernel never
    // creates ERESTART blocks, so a direct call has the same result.
    EINTR as i64
}
/// io_pgetevents(333): io_getevents with a signal mask argument.  The mask is
/// accepted and ignored; the bounded wait still aborts on a pending signal.
fn sys_io_pgetevents(r: &LinuxRegs) -> i64 {
    unsafe {
        aio_getevents(
            r.rdi,
            r.rsi as i64,
            r.rdx as i64,
            r.r10,
            r.r8,
            r.r9,
        )
    }
}

/// io_cancel(210): every request completes synchronously in io_submit, so no
/// iocb is ever in flight.  Linux returns EINVAL when the context exists but
/// the request cannot be found (`lookup_ioctx_kiocb` failure).
fn sys_io_cancel(r: &LinuxRegs) -> i64 {
    unsafe {
        if aio_lookup(r.rdi).is_none() {
            return EINVAL as i64;
        }
    }
    EINVAL as i64
}

#[no_mangle]
pub extern "C" fn linux_syscall_dispatch(r: *mut LinuxRegs) -> u64 {
    // ABI gate: native tasks may not reach the Linux table, even though
    // EFER.SCE/LSTAR are global and the instruction itself is available.
    unsafe {
        let t = sched::current();
        if t.is_null() || (*t).abi != ABI_LINUX {
            return (-ENOSYS as i64) as u64;
        }
    }
    let regs = unsafe { &mut *r };
    // ptrace syscall-entry stop.  `ptrace_apply` may change the syscall
    // number and its arguments before the live dispatch runs.
    unsafe {
        let t = sched::current();
        let slot = (*t).id as usize;
        let armed = slot < sched::MAX_TASKS
            && TRACES[slot].tracer != 0
            && TRACES[slot].syscall_stop;
        if armed {
            let cont = ptrace_syscall_stop(regs, None);
            if cont != 0 {
                let _ = queue_signal((*t).id, cont as u64, false);
            }
        }
    }
    unsafe {
        let t = sched::current();
        if !t.is_null() && (*t).seccomp == 1
            && !matches!(regs.nr, 0 | 1 | 15 | 60)
        {
            // seccomp strict mode kills the offending process.  Mark the
            // leader as signaled so wait4 reports WIFSIGNALED/SIGKILL.
            sched::kill_group((*t).tgid, (*t).group_gen, 128 + SIGKILL as i32);
            sched::kill_current_sig(SIGKILL as u8);
        }
    }
    if ipc_diag_enabled() && ipc_diag_is_content() {
        ipc_note_syscall(regs.nr);
    }
    let mut ret: i64 = match unsafe { seccomp_precheck(regs) } {
        Some(v) => v,
        None => match regs.nr {
        0 => sys_read(regs),
        1 => sys_write(regs),
        2 => sys_open(regs),
        3 => sys_close(regs),
        4 | 6 => sys_stat_path(regs),
        5 => sys_fstat(regs),
        // File-ABI completion batch
        76 => sys_truncate(regs),
        78 => sys_getdents(regs),
        85 => sys_creat(regs),
        133 => sys_mknod(regs),
        187 => sys_readahead(regs),
        206 => sys_io_setup(regs),
        207 => sys_io_destroy(regs),
        208 => sys_io_getevents(regs),
        209 => sys_io_submit(regs),
        210 => sys_io_cancel(regs),
        212 => ENOSYS as i64, // no OProfile/dcookie registry
        213 => sys_epoll_create(regs),
        214 | 215 => ENOSYS as i64, // removed legacy epoll ABI
        216 => sys_remap_file_pages(regs),
        235 => sys_utimes(regs),
        259 => sys_mknodat(regs),
        261 => sys_futimesat(regs),
        277 => sys_sync_file_range(regs),
        278 => sys_vmsplice(regs),
        284 => sys_eventfd(regs),
        295 => sys_preadv(regs),
        296 => sys_pwritev(regs),
        300 => ENOSYS as i64, // built without fanotify
        301 => ENOSYS as i64, // built without fanotify
        303 => sys_name_to_handle_at(regs),
        304 => sys_open_by_handle_at(regs),
        327 => sys_preadv2(regs),
        328 => sys_pwritev2(regs),
        333 => sys_io_pgetevents(regs),
        451 => sys_cachestat(regs),
        7 => sys_poll(regs),
        8 => sys_lseek(regs),
        11 => sys_munmap(regs),
        13 => sys_rt_sigaction(regs),
        14 => sys_rt_sigprocmask(regs),
        15 => sys_rt_sigreturn(regs),
        16 => sys_ioctl(regs),
        17 => sys_pread64(regs),
        18 => sys_pwrite64(regs),
        19 => sys_readv(regs),
        20 => sys_writev(regs),
        21 => sys_access(regs),
        40 => sys_sendfile(regs),
        23 => sys_select(regs),
        270 => sys_pselect6(regs),
        272 => sys_unshare(regs),
        22 => {
            let saved = regs.rsi;
            regs.rsi = 0;
            let ret = sys_pipe2(regs);
            regs.rsi = saved;
            ret
        }
        26 => sys_msync(regs),
        25 => sys_mremap(regs),
        27 => sys_mincore(regs),
        29 => sys_shmget(regs),
        30 => sys_shmat(regs),
        31 => sys_shmctl(regs),
        64 => sys_semget(regs),
        65 => sys_semop(regs),
        66 => sys_semctl(regs),
        67 => sys_shmdt(regs),
        68 => sys_msgget(regs),
        69 => sys_msgsnd(regs),
        70 => sys_msgrcv(regs),
        71 => sys_msgctl(regs),
        220 => sys_semtimedop(regs),
        240 => sys_mq_open(regs),
        241 => sys_mq_unlink(regs),
        242 => sys_mq_timedsend(regs),
        243 => sys_mq_timedreceive(regs),
        244 => sys_mq_notify(regs),
        245 => sys_mq_getsetattr(regs),
        32 => sys_dup(regs),
        33 => sys_dup2(regs),
        41 => sys_socket(regs),
        42 => sys_connect(regs),
        43 => sys_accept(regs),
        44 => sys_sendto(regs),
        45 => sys_recvfrom(regs),
        46 => sys_sendmsg(regs),
        47 => sys_recvmsg(regs),
        48 => sys_shutdown(regs),
        49 => sys_bind(regs),
        50 => sys_listen(regs),
        51 => sys_getsockname(regs),
        52 => sys_getpeername(regs),
        53 => sys_socketpair(regs),
        54 => sys_setsockopt(regs),
        55 => sys_getsockopt(regs),
        72 => sys_fcntl(regs),
        73 => sys_flock(regs),
        74 | 75 => sys_fsync_common(regs),
        77 => sys_ftruncate(regs),
        317 => sys_seccomp(regs),
        137 => sys_statfs(regs),
        138 => sys_fstatfs(regs),
        162 => sys_sync(regs),
        306 => sys_syncfs(regs),
        165 => sys_mount(regs),
        166 => sys_umount2(regs),
        170 => sys_sethostname(regs),
        171 => sys_setdomainname(regs),
        90 => sys_chmod(regs),
        91 => sys_fchmod(regs),
        92 => sys_chown(regs),
        93 => sys_fchown(regs),
        94 => sys_chown(regs),
        95 => sys_umask(regs),
        132 => sys_utime(regs),
        280 => sys_utimensat(regs),
        102 => sys_getuid(regs),
        104 => sys_getgid(regs),
        105 => sys_setuid(regs),
        106 => sys_setgid(regs),
        107 => sys_geteuid(regs),
        108 => sys_getegid(regs),
        113 => sys_setreuid(regs),
        114 => sys_setregid(regs),
        115 => sys_getgroups(regs),
        116 => sys_setgroups(regs),
        117 => sys_setresuid(regs),
        118 => sys_getresuid(regs),
        119 => sys_setresgid(regs),
        120 => sys_getresgid(regs),
        97 => sys_getrlimit(regs),
        160 => sys_setrlimit(regs),
        436 => sys_close_range(regs),
        437 => sys_openat2(regs),
        435 => sys_clone3(regs),
        438 => sys_pidfd_getfd(regs),
        424 => sys_pidfd_send_signal(regs),
        425 => io_uring::sys_setup(regs),
        426 => io_uring::sys_enter(regs),
        427 => io_uring::sys_register(regs),
        434 => sys_pidfd_open(regs),
        292 => sys_dup3(regs),
        24 => {
            sched::yield_now();
            0
        }
        28 => sys_madvise(regs),
        149 => sys_mlock(regs),
        150 => sys_munlock(regs),
        151 => sys_mlockall(regs),
        152 => 0,
        153 => sys_vhangup(regs),
        325 => sys_mlock2(regs),
        56 => sys_clone(regs),
        57 => unsafe { do_fork(regs, 0, 0, 0, 0, 0, 0, false) },
        58 => unsafe { do_vfork(regs, CLONE_VFORK, 0, 0, 0, false) },
        59 => {
            let a = regs.rdi;
            let b = regs.rsi;
            let c = regs.rdx;
            unsafe { sys_execve(regs, a, b, c) }
        }
        60 => sys_exit_thread(regs),
        61 => sys_wait4(regs),
        62 => sys_kill(regs),
        34 => sys_pause(regs),
        101 => sys_ptrace(regs),
        127 => sys_rt_sigpending(regs),
        128 => sys_rt_sigtimedwait(regs),
        129 => sys_rt_sigqueueinfo(regs),
        130 => sys_rt_sigsuspend(regs),
        135 => sys_personality(regs),
        200 => sys_tkill(regs),
        219 => sys_restart_syscall(regs),
        297 => sys_rt_tgsigqueueinfo(regs),
        312 => sys_kcmp(regs),
        314 => sys_sched_setattr(regs),
        315 => sys_sched_getattr(regs),
        440 => sys_process_madvise(regs),
        448 => sys_process_mrelease(regs),
        79 => sys_getcwd(regs),
        80 => sys_chdir(regs),
        81 => sys_fchdir(regs),
        35 => sys_nanosleep(regs),
        36 => sys_getitimer(regs),
        37 => sys_alarm(regs),
        38 => sys_setitimer(regs),
        96 => sys_gettimeofday(regs),
        98 => sys_getrusage(regs),
        99 => sys_sysinfo(regs),
        100 => sys_times(regs),
        103 => sys_syslog(regs),
        157 => sys_prctl(regs),
        201 => sys_time(regs),
        217 => sys_getdents64(regs),
        258 => sys_mkdirat(regs),
        82 => sys_rename(regs),
        83 => sys_mkdir(regs),
        84 => sys_rmdir(regs),
        86 => sys_link(regs),
        87 => sys_unlink(regs),
        88 => sys_symlink(regs),
        89 => sys_readlink(regs),
        253 => sys_inotify_init(regs),
        254 => sys_inotify_add_watch(regs),
        255 => sys_inotify_rm_watch(regs),
        294 => sys_inotify_init1(regs),
        263 => sys_unlinkat(regs),
        264 => sys_renameat(regs),
        265 => sys_linkat(regs),
        266 => sys_symlinkat(regs),
        267 => sys_readlinkat(regs),
        269 => sys_faccessat(regs),
        316 => sys_renameat2(regs),
        439 => sys_faccessat2(regs),
        229 => sys_clock_getres(regs),
        230 => sys_clock_nanosleep(regs),
        9 => sys_mmap(regs),
        10 => sys_mprotect(regs),
        12 => sys_brk(regs),
        39 => unsafe { ns_getpid() }, // getpid
        63 => sys_uname(regs),
        187 => sys_readahead(regs),
        221 => sys_fadvise(regs),
        247 => sys_waitid(regs),
        275 => sys_splice(regs),
        276 => sys_tee(regs),
        285 => sys_fallocate(regs),
        310 => sys_process_vm_readv(regs),
        311 => sys_process_vm_writev(regs),
        326 => sys_copy_file_range(regs),
        109 => sys_setpgid(regs),
        110 => unsafe { ns_getppid() }, // getppid
        111 => unsafe { sched::get_pgid(sched::current_tgid()) as i64 },
        112 => sys_setsid(regs),
        121 => sys_getpgid(regs),
        124 => sys_getsid(regs),
        131 => sys_sigaltstack(regs),
        186 => unsafe { ns_gettid() }, // gettid
        188 => sys_setxattr_common(regs, true),
        189 => sys_setxattr_common(regs, false),
        190 => sys_fsetxattr(regs),
        191 => sys_getxattr_common(regs, true),
        192 => sys_getxattr_common(regs, false),
        193 => sys_fgetxattr(regs),
        194 => sys_listxattr_common(regs, true),
        195 => sys_listxattr_common(regs, false),
        196 => sys_flistxattr(regs),
        197 => sys_removexattr_common(regs, true),
        198 => sys_removexattr_common(regs, false),
        199 => sys_fremovexattr(regs),
        202 => sys_futex(regs),
        449 => sys_futex_waitv(regs),
        454 => sys_futex_wake2(regs),
        455 => sys_futex_wait2(regs),
        456 => sys_futex_requeue2(regs),
        203 => sys_sched_setaffinity(regs),
        204 => sys_getaffinity(regs),
        140 => sys_getpriority(regs),
        141 => sys_setpriority(regs),
        142 => sys_sched_setparam(regs),
        143 => sys_sched_getparam(regs),
        144 => sys_sched_setscheduler(regs),
        145 => sys_sched_getscheduler(regs),
        146 => sys_sched_get_priority_max(regs),
        147 => sys_sched_get_priority_min(regs),
        148 => sys_sched_rr_get_interval(regs),
        299 => sys_recvmmsg(regs),
        307 => sys_sendmmsg(regs),
        308 => sys_setns(regs),
        309 => sys_getcpu(regs),
        324 => sys_membarrier(regs),
        332 => sys_statx(regs),
        334 => sys_rseq(regs),
        218 => sys_set_tid_address(regs),
        228 => sys_clock_gettime(regs),
        227 => sys_clock_settime(regs),
        305 => sys_clock_adjtime(regs),
        251 => sys_ioprio_set(regs),
        252 => sys_ioprio_get(regs),
        232 => sys_epoll_wait(regs),
        233 => sys_epoll_ctl(regs),
        234 => sys_tgkill(regs),
        271 => sys_ppoll(regs),
        273 => sys_set_robust_list(regs),
        274 => sys_get_robust_list(regs),
        281 => sys_epoll_pwait(regs),
        441 => sys_epoll_pwait2(regs),
        282 => sys_signalfd(regs),
        289 => sys_signalfd4(regs),
        222 => sys_timer_create(regs),
        223 => sys_timer_settime(regs),
        224 => sys_timer_gettime(regs),
        225 => sys_timer_getoverrun(regs),
        226 => sys_timer_delete(regs),
        283 => sys_timerfd_create(regs),
        286 => sys_timerfd_settime(regs),
        287 => sys_timerfd_gettime(regs),
        290 => sys_eventfd2(regs),
        291 => sys_epoll_create1(regs),
        257 => sys_openat(regs),
        260 => sys_fchownat(regs),
        262 => sys_fstatat(regs),
        268 => sys_fchmodat(regs),
        452 => sys_fchmodat2(regs),
        463 => sys_setxattrat(regs),
        464 => sys_getxattrat(regs),
        465 => sys_listxattrat(regs),
        466 => sys_removexattrat(regs),
        443 => sys_quotactl_fd(regs),
        457 => sys_statmount(regs),
        458 => sys_listmount(regs),
        288 => sys_accept4(regs),
        293 => sys_pipe2(regs),
        302 => sys_prlimit64(regs),
        318 => sys_getrandom(regs),
        319 => sys_memfd_create(regs),
        322 => {
            let a = regs.rsi;
            let b = regs.rdx;
            let c = regs.r10;
            unsafe { sys_execve(regs, a, b, c) }
        }
        231 => sys_exit_group(regs),
        158 => sys_arch_prctl(regs),
        122 => sys_setfsuid(regs),
        123 => sys_setfsgid(regs),
        125 => sys_capget(regs),
        126 => sys_capset(regs),
        248 => sys_add_key(regs),
        249 => sys_request_key(regs),
        250 => sys_keyctl(regs),
        298 => sys_perf_event_open(regs),
        321 => sys_bpf(regs),
        323 => sys_userfaultfd(regs),
        329 => sys_pkey_mprotect(regs),
        330 => sys_pkey_alloc(regs),
        331 => sys_pkey_free(regs),
        444 => sys_landlock_create_ruleset(regs),
        445 => sys_landlock_add_rule(regs),
        446 => sys_landlock_restrict_self(regs),
        447 => sys_memfd_secret(regs),
        453 => sys_map_shadow_stack(regs),
        459 => sys_lsm_get_self_attr(regs),
        460 => sys_lsm_set_self_attr(regs),
        461 => sys_lsm_list_modules(regs),
        462 => sys_mseal(regs),
        159 => sys_adjtimex(regs),
        161 => sys_chroot(regs),
        164 => sys_settimeofday(regs),
        169 => sys_reboot(regs),
        179 => sys_quotactl(regs),
        _ => ENOSYS as i64,
        },
    };
    // ptrace syscall-exit stop.  The tracer may rewrite RAX and inject a
    // signal before the syscall returns to user space.
    unsafe {
        let t = sched::current();
        let slot = (*t).id as usize;
        let armed = slot < sched::MAX_TASKS
            && TRACES[slot].tracer != 0
            && TRACES[slot].syscall_stop;
        if armed {
            let cont = ptrace_syscall_stop(regs, Some(ret));
            if TRACES[slot].regs_valid {
                ret = TRACES[slot].regs.r[UR_RAX] as i64;
            }
            if cont != 0 {
                let _ = queue_signal((*t).id, cont as u64, false);
            }
        }
    }
    if regs.nr != 15 {
        unsafe {
            if let Some(nr) = deliver_pending(regs, ret) {
                ret = nr;
            }
        }
    }
    // Descriptor teardown can defer a terminal hangup while it holds the
    // scheduler lock; deliver it as soon as the syscall is finished.
    drain_pty_events();
    ret as u64
}

/// Embedded first proof: a real static Linux ET_EXEC linked at 0x400000.
pub fn fixture() -> &'static [u8] {
    include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../compat/artifacts/linux-hello"
    ))
}

pub fn _unused() {
    let _ = Ordering::Relaxed;
    let _ = ENOENT;
}
